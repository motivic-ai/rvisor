use super::types::{
    CurrentTgidFn, ProcArch, ProcMountsProvider, ProcProcessInfo, ProcProcessProvider, ProcRlimit,
    ProcSystemStats, ProcVmaInfo, current_proc_tgid, format_maps_line, truncate_comm,
};
use super::{MAX_PROC_FD, MAX_PROC_TASK_ID};
use crate::abi::{MountFlags, major, minor};
use crate::fd_table::FdTable;
use crate::fs::{DENTRY_FLAG_DEAD, DENTRY_FLAG_UNLINKED};
use crate::ops::FileKind;
use crate::vfs::Vfs;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{FileDescription, Task, ThreadGroup};
use rvisor_kernel_frames::PAGE_SIZE;
use rvisor_kernel_mm::{NamedVmaInfo, VmaInfo};
use rvisor_kernel_table::{Handle, RegisteredThread};
use rvisor_kernel_task::{ClockId, TaskTables};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Arc, Weak};

/// Linux `arch/arm64/kernel/cpuinfo.c` `hwcap_str` names for the guest-visible
/// `AT_HWCAP` allowlist (`rvisor_kernel_arch::arm64::hwcap::GUEST`), in bit order.
const ARM64_HWCAP_FEATURES: &[(u64, &str)] = &[
    (rvisor_kernel_arch::arm64::hwcap::FP, "fp"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMD, "asimd"),
    (rvisor_kernel_arch::arm64::hwcap::EVTSTRM, "evtstrm"),
    (rvisor_kernel_arch::arm64::hwcap::AES, "aes"),
    (rvisor_kernel_arch::arm64::hwcap::PMULL, "pmull"),
    (rvisor_kernel_arch::arm64::hwcap::SHA1, "sha1"),
    (rvisor_kernel_arch::arm64::hwcap::SHA2, "sha2"),
    (rvisor_kernel_arch::arm64::hwcap::CRC32, "crc32"),
    (rvisor_kernel_arch::arm64::hwcap::ATOMICS, "atomics"),
    (rvisor_kernel_arch::arm64::hwcap::FPHP, "fphp"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDHP, "asimdhp"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDRDM, "asimdrdm"),
    (rvisor_kernel_arch::arm64::hwcap::JSCVT, "jscvt"),
    (rvisor_kernel_arch::arm64::hwcap::FCMA, "fcma"),
    (rvisor_kernel_arch::arm64::hwcap::LRCPC, "lrcpc"),
    (rvisor_kernel_arch::arm64::hwcap::DCPOP, "dcpop"),
    (rvisor_kernel_arch::arm64::hwcap::SHA3, "sha3"),
    (rvisor_kernel_arch::arm64::hwcap::SM3, "sm3"),
    (rvisor_kernel_arch::arm64::hwcap::SM4, "sm4"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDDP, "asimddp"),
    (rvisor_kernel_arch::arm64::hwcap::SHA512, "sha512"),
    (rvisor_kernel_arch::arm64::hwcap::ASIMDFHM, "asimdfhm"),
    (rvisor_kernel_arch::arm64::hwcap::DIT, "dit"),
    (rvisor_kernel_arch::arm64::hwcap::USCAT, "uscat"),
    (rvisor_kernel_arch::arm64::hwcap::ILRCPC, "ilrcpc"),
    (rvisor_kernel_arch::arm64::hwcap::FLAGM, "flagm"),
];

/// Linux `arch/arm64/kernel/cpuinfo.c` `hwcap_str` names for the guest-visible
/// `AT_HWCAP2` allowlist (`rvisor_kernel_arch::arm64::hwcap2::GUEST`), in bit order.
const ARM64_HWCAP2_FEATURES: &[(u64, &str)] = &[
    (rvisor_kernel_arch::arm64::hwcap2::DCPODP, "dcpodp"),
    (rvisor_kernel_arch::arm64::hwcap2::FLAGM2, "flagm2"),
    (rvisor_kernel_arch::arm64::hwcap2::FRINT, "frint"),
    (rvisor_kernel_arch::arm64::hwcap2::I8MM, "i8mm"),
    (rvisor_kernel_arch::arm64::hwcap2::BF16, "bf16"),
    (rvisor_kernel_arch::arm64::hwcap2::DGH, "dgh"),
];

const _: () = {
    const fn table_mask(table: &[(u64, &str)]) -> u64 {
        let mut mask = 0u64;
        let mut prev = 0u64;
        let mut i = 0;
        while i < table.len() {
            let bit = table[i].0;
            assert!(bit.is_power_of_two());
            assert!(bit > prev);
            mask |= bit;
            prev = bit;
            i += 1;
        }
        mask
    }
    assert!(table_mask(ARM64_HWCAP_FEATURES) == rvisor_kernel_arch::arm64::hwcap::GUEST);
    assert!(table_mask(ARM64_HWCAP2_FEATURES) == rvisor_kernel_arch::arm64::hwcap2::GUEST);
};

pub(super) struct ProcContext {
    pub(super) num_cpus: u32,
    pub(super) arch: ProcArch,
    pub(super) arm64_hwcap: u64,
    pub(super) arm64_hwcap2: u64,
    pub(super) kernel_version: String,
    pub(super) boot_monotonic_ns: u64,
    pub(super) boot_realtime_secs: Option<u64>,
    pub(super) tasks: Arc<TaskTables>,
    pub(super) stats: Arc<dyn ProcSystemStats>,
    pub(super) mounts: Option<Arc<dyn ProcMountsProvider>>,
    pub(super) processes: Arc<dyn ProcProcessProvider>,
    pub(super) vfs: Option<Weak<Vfs>>,
    pub(super) current_tgid_fn: Option<CurrentTgidFn>,
}

impl ProcContext {
    pub(super) fn is_pid_live(&self, pid: u32) -> bool {
        pid > 0 && self.tasks.find_thread_group_by_pid(pid).is_some()
    }

    pub(super) fn find_task_in_group(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        tid: u32,
    ) -> Option<Handle<Task>> {
        if pid == 0 || tid == 0 || pid > MAX_PROC_TASK_ID || tid > MAX_PROC_TASK_ID {
            return None;
        }
        let task = self.tasks.find_task_by_tid(tid)?;
        let meta = self.tasks.task_meta(thread, task)?;
        (meta.tgid == pid).then_some(task)
    }

    pub(super) fn live_tids_in_group(
        &self,
        thread: &RegisteredThread,
        pid: u32,
    ) -> Option<Vec<u32>> {
        if pid == 0 || pid > MAX_PROC_TASK_ID {
            return None;
        }
        let tg = self.tasks.find_thread_group_by_pid(pid)?;
        let tasks = self.tasks.thread_group_tasks(tg)?;
        let mut tids = Vec::with_capacity(tasks.len());
        for task in tasks {
            if let Some(meta) = self.tasks.task_meta(thread, task)
                && meta.tid > 0
                && meta.tid <= MAX_PROC_TASK_ID
            {
                tids.push(meta.tid);
            }
        }
        tids.sort_unstable();
        tids.dedup();
        Some(tids)
    }

    pub(super) fn task_comm_string(&self, pid: u32, task: Option<Handle<Task>>) -> String {
        if let Some(t) = task {
            let raw = self.tasks.comm(t);
            let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            if len > 0 {
                let s = String::from_utf8_lossy(&raw[..len]);
                return truncate_comm(&s);
            }
        }
        truncate_comm(&self.proc_info(pid).comm)
    }

    pub(super) fn caller_tgid(&self) -> Option<u32> {
        if let Some(cb) = &self.current_tgid_fn
            && let Some(pid) = cb()
            && pid > 0
        {
            return Some(pid);
        }
        current_proc_tgid().filter(|&pid| pid > 0)
    }

    /// Linux `fs/proc/base.c:comm_write` requires `same_thread_group(current, target)`
    /// and returns `-EINVAL` otherwise (even as root). When a caller TGID is explicitly
    /// bound (via `current_tgid_fn` or `enter_proc_tgid`), reject cross-thread-group
    /// `comm` writes; when unbound (unit tests without a bound task context), stay
    /// permissive.
    pub(super) fn check_same_thread_group_comm_write(&self, target_pid: u32) -> Result<(), Errno> {
        if let Some(caller) = self.caller_tgid()
            && caller != target_pid
        {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    pub(super) fn write_task_comm(
        &self,
        pid: u32,
        tid: u32,
        task: Handle<Task>,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.check_same_thread_group_comm_write(pid)?;
        let raw = data.split(|&b| b == 0).next().unwrap_or(data);
        let s = core::str::from_utf8(raw).map_err(|_| Errno::EINVAL)?;
        let comm = truncate_comm(s);
        self.tasks.set_comm(task, comm.as_bytes());
        if tid == pid {
            let _ = self.processes.set_comm(pid, comm);
        }
        Ok(data.len())
    }

    pub(super) fn live_tgids(
        &self,
        thread: &RegisteredThread,
    ) -> Vec<(u32, rvisor_kernel_table::Handle<ThreadGroup>)> {
        let mut out = Vec::new();
        self.tasks.thread_groups_table().for_each_live(|tg| {
            if let Some(meta) = self.tasks.thread_group_meta(thread, tg)
                && meta.tgid != 0
            {
                out.push((meta.tgid, tg));
            }
        });
        out.sort_by_key(|&(tgid, _)| tgid);
        out.dedup_by_key(|&mut (tgid, _)| tgid);
        out
    }

    pub(super) fn resolve_self_tgid(&self, thread: &RegisteredThread) -> u32 {
        if let Some(pid) = self.caller_tgid() {
            return pid;
        }
        let init_tg = self.tasks.init_thread_group();
        if init_tg.is_valid()
            && let Some(meta) = self.tasks.thread_group_meta(thread, init_tg)
            && meta.tgid > 0
        {
            return meta.tgid;
        }
        if let Some(&(first, _)) = self.live_tgids(thread).first() {
            return first;
        }
        1
    }

    pub(super) fn proc_info(&self, pid: u32) -> ProcProcessInfo {
        self.processes.process_info(pid).unwrap_or_default()
    }

    /// Thread-group leader of process `pid`.
    pub(super) fn leader(&self, thread: &RegisteredThread, pid: u32) -> Option<Handle<Task>> {
        let tg = self.tasks.find_thread_group_by_pid(pid)?;
        self.tasks
            .find_task_by_tid(pid)
            .or_else(|| Some(self.tasks.thread_group_meta(thread, tg)?.leader))
            .filter(|h| h.is_valid())
    }

    /// The leader's `comm` (set by `execve` and `PR_SET_NAME`), else the provider's.
    pub(super) fn comm(&self, thread: &RegisteredThread, pid: u32) -> String {
        let raw = self
            .leader(thread, pid)
            .map(|t| self.tasks.comm(t))
            .unwrap_or_default();
        let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if len == 0 {
            return truncate_comm(&self.proc_info(pid).comm);
        }
        truncate_comm(&String::from_utf8_lossy(&raw[..len]))
    }

    /// Live mappings of process `pid`, if a [`ProcMemory`] is installed.
    pub(super) fn live_vmas(&self, thread: &RegisteredThread, pid: u32) -> Option<Vec<VmaInfo>> {
        let memory = self.vfs.as_ref()?.upgrade()?.proc_memory()?;
        let leader = self.leader(thread, pid)?;
        let space = self.tasks.task_handles(thread, leader)?.address_space;
        space.is_valid().then(|| memory.vmas(space))
    }

    /// Live named mappings of process `pid`, if a [`ProcMemory`] is installed.
    pub(super) fn live_named_vmas(
        &self,
        thread: &RegisteredThread,
        pid: u32,
    ) -> Option<Vec<NamedVmaInfo>> {
        let memory = self.vfs.as_ref()?.upgrade()?.proc_memory()?;
        let leader = self.leader(thread, pid)?;
        let space = self.tasks.task_handles(thread, leader)?.address_space;
        space.is_valid().then(|| memory.named_vmas(space))
    }

    pub(super) fn resolve_proc_vma<'a>(
        &self,
        thread: &RegisteredThread,
        named: &'a NamedVmaInfo,
        cache: &mut HashMap<(u64, u64, &'a str), (bool, Option<String>)>,
    ) -> ProcVmaInfo {
        let (deleted, live_path) = match named.origin.as_deref() {
            Some(orig) if orig.mount.is_valid() && orig.dentry.is_valid() => {
                let key = (orig.dev, orig.ino, orig.path.as_ref());
                let (del, path) = cache.entry(key).or_insert_with(|| {
                    let Some(vfs) = self.vfs.as_ref().and_then(Weak::upgrade) else {
                        return (orig.deleted, None);
                    };
                    let deleted = if orig.deleted {
                        true
                    } else {
                        vfs.is_dentry_unlinked(
                            thread,
                            orig.mount,
                            orig.dentry,
                            &orig.path,
                            orig.dev,
                            orig.ino,
                        )
                    };
                    let live_path =
                        vfs.mounts()
                            .resolve_dentry_path(thread, orig.mount, orig.dentry);
                    (deleted, live_path)
                });
                (*del, path.as_deref())
            }
            _ => (false, None),
        };
        ProcVmaInfo::from_named_vma_info_with_path(named, deleted, live_path)
    }

    pub(super) fn vm_size_bytes(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        info: &ProcProcessInfo,
    ) -> u64 {
        match self.live_vmas(thread, pid) {
            Some(vmas) => vmas.iter().map(|v| v.end - v.start).sum(),
            None => info.effective_vm_size_bytes(),
        }
    }

    pub(super) fn fd_table(&self, pid: u32) -> Option<Arc<FdTable>> {
        self.vfs
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|vfs| vfs.proc_files(pid))
            .or_else(|| self.proc_info(pid).fd_table)
    }

    /// Open file description behind `fd` of process `pid`.
    pub(super) fn fd_file(&self, pid: u32, fd: u32) -> Option<Handle<FileDescription>> {
        let fd_table = self.fd_table(pid)?;
        fd_table
            .list_open_fds()
            .into_iter()
            .find_map(|(n, h)| (n == fd).then_some(h))
    }

    pub(super) fn format_pid_statm(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let info = self.proc_info(pid);
        let page = PAGE_SIZE as u64;
        let size = self.vm_size_bytes(thread, pid, &info) / page;
        let resident = info.vm_rss_bytes / page;
        let _ = writeln!(out, "{size} {resident} 0 0 0 0 0");
        Ok(())
    }

    /// `/proc/<pid>/fdinfo/<fd>`: `pos`, `flags` (octal, with `O_LARGEFILE` and
    /// `O_CLOEXEC` as Linux reports them) and `mnt_id`.
    pub(super) fn format_fdinfo(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        fd: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let file = self.fd_file(pid, fd).ok_or(Errno::ENOENT)?;
        let vfs = self
            .vfs
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or(Errno::ENOENT)?;
        let cloexec = self
            .fd_table(pid)
            .and_then(|t| t.get_fd_flags(fd).ok())
            .is_some_and(|f| f & crate::abi::FD_CLOEXEC != 0);
        let (pos, flags, mount) = {
            let pin = thread.pin();
            let files = vfs.file_table();
            let meta = files.meta_lockfree(&pin, file).ok_or(Errno::ENOENT)?;
            let pos = files.offset(&pin, file).unwrap_or(0);
            let flags = files.status_flags(&pin, file).map_or(0, |f| f.bits());
            (pos, flags, meta.mount)
        };
        let flags = guest_open_flags(self.arch, flags | crate::abi::O_LARGEFILE)
            | if cloexec { crate::abi::O_CLOEXEC } else { 0 };
        let mnt_id = if mount.is_valid() {
            u64::from(mount.index) + 1
        } else {
            0
        };
        let _ = writeln!(out, "pos:\t{pos}\nflags:\t0{flags:o}\nmnt_id:\t{mnt_id}");
        Ok(())
    }

    pub(super) fn list_open_fds(&self, thread: &RegisteredThread, pid: u32) -> Vec<(u32, String)> {
        let info = self.proc_info(pid);
        let mut map: BTreeMap<u32, String> = BTreeMap::new();
        if let Some(fd_table) = self.fd_table(pid) {
            let vfs_opt = self.vfs.as_ref().and_then(Weak::upgrade);
            for (fd, file_h) in fd_table.list_open_fds() {
                if fd > MAX_PROC_FD {
                    continue;
                }
                let target = match &vfs_opt {
                    Some(vfs) => describe_file_description(vfs, thread, file_h),
                    None => Some(format!("anon_inode:[fd-{fd}]")),
                };
                if let Some(target) = target {
                    map.insert(fd, target);
                }
            }
        }
        for (fd, target) in info.custom_fds {
            if fd <= MAX_PROC_FD {
                map.insert(fd, target);
            }
        }
        map.into_iter().collect()
    }

    pub(super) fn resolve_fd_target(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        fd: u32,
    ) -> Option<String> {
        if fd > MAX_PROC_FD {
            return None;
        }
        let info = self.proc_info(pid);
        if let Some(custom) = info.custom_fds.get(&fd) {
            return Some(custom.clone());
        }
        if let Some(fd_table) = self.fd_table(pid) {
            for (open_fd, file_h) in fd_table.list_open_fds() {
                if open_fd == fd {
                    let vfs_opt = self.vfs.as_ref().and_then(Weak::upgrade);
                    return match &vfs_opt {
                        Some(vfs) => describe_file_description(vfs, thread, file_h),
                        None => Some(format!("anon_inode:[fd-{fd}]")),
                    };
                }
            }
        }
        None
    }

    pub(super) fn format_mounts(&self, thread: &RegisteredThread, out: &mut Vec<u8>) {
        self.format_mount_table(thread, out, false);
    }

    /// `/proc/<pid>/mounts` lines, or `/proc/<pid>/mountinfo` lines when `info`
    /// (mount ids are table indices; every mount is private and has its fs root at `/`).
    pub(super) fn format_mount_table(
        &self,
        thread: &RegisteredThread,
        out: &mut Vec<u8>,
        info: bool,
    ) {
        let Some(provider) = &self.mounts else {
            return;
        };
        let mounts = provider.list_mounts(thread);
        let root_id = mounts.first().map_or(0, |m| m.mount.index);
        for m in mounts {
            let source = match m.fs_type {
                "proc" => "proc",
                "sysfs" => "sysfs",
                "cgroup2" => "cgroup2",
                "tmpfs" => "tmpfs",
                "devfs" => "devtmpfs",
                "devpts" => "devpts",
                other => other,
            };
            let mut opts = Vec::new();
            if m.flags.contains(MountFlags::RDONLY) {
                opts.push("ro");
            } else {
                opts.push("rw");
            }
            if m.flags.contains(MountFlags::NOSUID) {
                opts.push("nosuid");
            }
            if m.flags.contains(MountFlags::NODEV) {
                opts.push("nodev");
            }
            if m.flags.contains(MountFlags::NOEXEC) {
                opts.push("noexec");
            }
            opts.push("relatime");
            if info {
                let parent = if m.parent.is_valid() {
                    m.parent.index
                } else {
                    root_id
                };
                let _ = writeln!(
                    out,
                    "{} {} {}:{} / {} {} - {} {} {}",
                    m.mount.index,
                    parent,
                    major(m.dev),
                    minor(m.dev),
                    m.mountpoint,
                    opts.join(","),
                    m.fs_type,
                    source,
                    if m.flags.contains(MountFlags::RDONLY) {
                        "ro"
                    } else {
                        "rw"
                    }
                );
                continue;
            }
            let _ = writeln!(
                out,
                "{} {} {} {} 0 0",
                source,
                m.mountpoint,
                m.fs_type,
                opts.join(",")
            );
        }
    }

    pub(super) fn write_arm64_features(&self, out: &mut Vec<u8>) {
        let hwcap = self.arm64_hwcap & rvisor_kernel_arch::arm64::hwcap::GUEST;
        let hwcap2 = self.arm64_hwcap2 & rvisor_kernel_arch::arm64::hwcap2::GUEST;
        let _ = write!(out, "Features\t:");
        for &(bit, name) in ARM64_HWCAP_FEATURES {
            if hwcap & bit != 0 {
                let _ = write!(out, " {name}");
            }
        }
        for &(bit, name) in ARM64_HWCAP2_FEATURES {
            if hwcap2 & bit != 0 {
                let _ = write!(out, " {name}");
            }
        }
        let _ = writeln!(out);
    }

    pub(super) fn format_cpuinfo(&self, out: &mut Vec<u8>) {
        match self.arch {
            ProcArch::Aarch64 => {
                for cpu in 0..self.num_cpus {
                    let _ = writeln!(out, "processor\t: {cpu}");
                    let _ = writeln!(out, "BogoMIPS\t: 100.00");
                    self.write_arm64_features(out);
                    let _ = writeln!(out, "CPU implementer\t: 0x41");
                    let _ = writeln!(out, "CPU architecture: 8");
                    let _ = writeln!(out, "CPU variant\t: 0x0");
                    let _ = writeln!(out, "CPU part\t: 0xd0c");
                    let _ = writeln!(out, "CPU revision\t: 0");
                    let _ = writeln!(out);
                }
            }
            ProcArch::X86_64 => {
                for cpu in 0..self.num_cpus {
                    let _ = writeln!(out, "processor\t: {cpu}");
                    let _ = writeln!(out, "vendor_id\t: GenuineIntel");
                    let _ = writeln!(out, "cpu family\t: 6");
                    let _ = writeln!(out, "model\t\t: 85");
                    let _ = writeln!(out, "model name\t: rvisor Virtual CPU");
                    let _ = writeln!(out, "stepping\t: 7");
                    let _ = writeln!(out, "cpu MHz\t\t: 2400.000");
                    let _ = writeln!(out, "cache size\t: 16384 KB");
                    let _ = writeln!(out, "physical id\t: 0");
                    let _ = writeln!(out, "siblings\t: {}", self.num_cpus);
                    let _ = writeln!(out, "core id\t\t: {cpu}");
                    let _ = writeln!(out, "cpu cores\t: {}", self.num_cpus);
                    let _ = writeln!(
                        out,
                        "flags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 ss ht syscall nx pdpe1gb rdtscp lm constant_tsc rep_good nopl xtopology cpuid tsc_known_freq pni pclmulqdq ssse3 fma cx16 sse4_1 sse4_2 x2apic movbe popcnt aes xsave avx f16c rdrand"
                    );
                    let _ = writeln!(out);
                }
            }
        }
    }

    pub(super) fn format_meminfo(&self, out: &mut Vec<u8>) {
        let snap = self.stats.memory_snapshot();
        let kb = |bytes: u64| bytes / 1024;
        let mem_total = kb(snap.total_bytes);
        let mem_free = kb(snap.free_bytes);
        let mem_avail = kb(snap.available_bytes);
        let buffers = kb(snap.buffers_bytes);
        let cached = kb(snap.cached_bytes);
        let slab = kb(snap.slab_bytes);
        let swap_total = kb(snap.swap_total_bytes);
        let swap_free = kb(snap.swap_free_bytes);
        let active = mem_total.saturating_sub(mem_free);

        let _ = writeln!(out, "MemTotal:       {mem_total:>8} kB");
        let _ = writeln!(out, "MemFree:        {mem_free:>8} kB");
        let _ = writeln!(out, "MemAvailable:   {mem_avail:>8} kB");
        let _ = writeln!(out, "Buffers:        {buffers:>8} kB");
        let _ = writeln!(out, "Cached:         {cached:>8} kB");
        let _ = writeln!(out, "SwapCached:     {:>8} kB", 0);
        let _ = writeln!(out, "Active:         {active:>8} kB");
        let _ = writeln!(out, "Inactive:       {:>8} kB", 0);
        let _ = writeln!(out, "SwapTotal:      {swap_total:>8} kB");
        let _ = writeln!(out, "SwapFree:       {swap_free:>8} kB");
        let _ = writeln!(out, "Dirty:          {:>8} kB", 0);
        let _ = writeln!(out, "Writeback:      {:>8} kB", 0);
        let _ = writeln!(
            out,
            "AnonPages:      {:>8} kB",
            active.saturating_sub(cached.saturating_add(buffers).saturating_add(slab))
        );
        let _ = writeln!(out, "Mapped:         {:>8} kB", 0);
        let _ = writeln!(out, "Shmem:          {:>8} kB", 0);
        let _ = writeln!(out, "Slab:           {slab:>8} kB");
        let _ = writeln!(out, "SReclaimable:   {slab:>8} kB");
        let _ = writeln!(out, "SUnreclaim:     {:>8} kB", 0);
        let _ = writeln!(out, "CommitLimit:    {mem_total:>8} kB");
        let _ = writeln!(out, "Committed_AS:   {active:>8} kB");
    }

    pub(super) fn format_uptime(&self, out: &mut Vec<u8>) {
        let now_ns = self.tasks.now_nanos(ClockId::Boottime);
        let elapsed_ns = now_ns.saturating_sub(self.boot_monotonic_ns);
        let total_cs = elapsed_ns / 10_000_000;
        let secs = total_cs / 100;
        let cs = total_cs % 100;
        let idle_cs = total_cs.saturating_mul(self.num_cpus as u64);
        let idle_secs = idle_cs / 100;
        let idle_rem = idle_cs % 100;
        let _ = writeln!(out, "{secs}.{cs:02} {idle_secs}.{idle_rem:02}");
    }

    pub(super) fn format_stat(&self, thread: &RegisteredThread, out: &mut Vec<u8>) {
        let now_ns = self.tasks.now_nanos(ClockId::Boottime);
        let elapsed_ns = now_ns.saturating_sub(self.boot_monotonic_ns);
        let elapsed_ticks = elapsed_ns / 10_000_000;
        let total_idle = elapsed_ticks.saturating_mul(self.num_cpus as u64);
        let btime = self.boot_realtime_secs.unwrap_or_else(|| {
            let realtime_secs = self.tasks.now_nanos(ClockId::Realtime) / 1_000_000_000;
            let boottime_secs = elapsed_ns / 1_000_000_000;
            realtime_secs.saturating_sub(boottime_secs)
        });
        let _ = writeln!(out, "cpu  0 0 0 {total_idle} 0 0 0 0 0 0");
        for cpu in 0..self.num_cpus {
            let _ = writeln!(out, "cpu{cpu} 0 0 0 {elapsed_ticks} 0 0 0 0 0 0");
        }
        let _ = writeln!(out, "intr 0");
        let _ = writeln!(out, "ctxt {}", self.stats.context_switches());
        let _ = writeln!(out, "btime {btime}");
        let live_procs = self.live_tgids(thread).len() as u64;
        let processes = self.stats.total_forks().max(live_procs).max(1);
        let procs_running = (self.tasks.alive_tasks().len() as u64).max(1);
        let _ = writeln!(out, "processes {processes}");
        let _ = writeln!(out, "procs_running {procs_running}");
        let _ = writeln!(out, "procs_blocked 0");
    }

    pub(super) fn format_loadavg(&self, thread: &RegisteredThread, out: &mut Vec<u8>) {
        let running = self.tasks.alive_tasks().len().max(1);
        let total_entities = running;
        let last_pid = self.live_tgids(thread).last().map_or(1, |&(pid, _)| pid);
        let _ = writeln!(out, "0.00 0.00 0.00 {running}/{total_entities} {last_pid}");
    }

    pub(super) fn task_state_char_and_desc(
        &self,
        tg: rvisor_kernel_table::Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
    ) -> (char, &'static str) {
        if self.tasks.thread_group_is_zombie(tg).unwrap_or(false) {
            return ('Z', "zombie");
        }
        let live = self.tasks.thread_group_live_tasks(tg).unwrap_or(0);
        if live == 0 {
            return ('Z', "zombie");
        }
        if self.tasks.is_group_stopped(tg) {
            return ('T', "stopped");
        }
        if let Some(t) = task
            && self.tasks.waiters().is_in_interruptible_wait(t)
        {
            return ('S', "sleeping");
        }
        ('R', "running")
    }

    /// Standard 52-field Linux `/proc/<pid>/stat` and `/proc/<pid>/task/<tid>/stat` formatter.
    pub(super) fn format_task_stat(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        tid: u32,
        task: Option<Handle<Task>>,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let tg = self
            .tasks
            .find_thread_group_by_pid(pid)
            .ok_or(Errno::ESRCH)?;
        let info = self.proc_info(pid);
        let comm = self.task_comm_string(pid, task);
        let (state_ch, _) = self.task_state_char_and_desc(tg, task);
        let ppid = self.tasks.thread_group_ppid(tg, thread).unwrap_or(0);
        let (pgid, sid) = self.tasks.thread_group_pgid_sid(tg).unwrap_or((pid, pid));
        let num_threads = self.tasks.thread_group_live_tasks(tg).unwrap_or(1).max(1);
        let exit_code = self.tasks.thread_group_wait_status(tg).unwrap_or(0);
        let vsize = self.vm_size_bytes(thread, pid, &info);
        let rss_pages = info.vm_rss_bytes / PAGE_SIZE as u64;
        let (tty_nr, tpgid) = self.task_controlling_tty_and_tpgid(thread, pid, task);

        // Exact 52 space-separated Linux fields (fields 1..=52).
        let _ = writeln!(
            out,
            "{tid} ({comm}) {state_ch} {ppid} {pgid} {sid} \
             {tty_nr} {tpgid} 4194304 0 0 0 0 0 0 0 0 20 0 {num_threads} \
             0 {starttime} {vsize} {rss_pages} {rsslim} \
             0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 {exit_code}",
            starttime = info.starttime_ticks,
            rsslim = u64::MAX,
        );
        Ok(())
    }

    /// Resolve Linux `/proc/<pid>/stat` fields 7 (`tty_nr`, `new_encode_dev`) and 8 (`tpgid`).
    pub(super) fn task_controlling_tty_and_tpgid(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        task: Option<Handle<Task>>,
    ) -> (i32, i32) {
        let Some(t) = task.or_else(|| self.leader(thread, pid)) else {
            return (0, -1);
        };
        let Some(handles) = self.tasks.task_handles(thread, t) else {
            return (0, -1);
        };
        if !handles.fs_context.is_valid() {
            return (0, -1);
        }
        let Some(vfs) = self.vfs.as_ref().and_then(Weak::upgrade) else {
            return (0, -1);
        };
        let Some(pty_id) = vfs.controlling_tty(handles.fs_context).ok().flatten() else {
            return (0, -1);
        };
        let Some(pty) = vfs.pty_registry().get(pty_id) else {
            return (0, -1);
        };
        let index = pty.index();
        let (_, fg) = vfs.pty_registry().session(pty_id).unwrap_or((0, 0));
        let major = crate::pty::UNIX98_PTY_SLAVE_MAJOR;
        let tty_nr = ((major & 0xfff) << 8) | (index & 0xff) | ((index & !0xff) << 12);
        (tty_nr as i32, fg)
    }

    pub(super) fn format_pid_stat(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        self.format_task_stat(thread, pid, pid, self.leader(thread, pid), out)
    }

    pub(super) fn format_task_status(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        tid: u32,
        task: Option<Handle<Task>>,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        let tg = self
            .tasks
            .find_thread_group_by_pid(pid)
            .ok_or(Errno::ESRCH)?;
        let info = self.proc_info(pid);
        let comm = self.task_comm_string(pid, task);
        let (state_ch, state_desc) = self.task_state_char_and_desc(tg, task);
        let ppid = self.tasks.thread_group_ppid(tg, thread).unwrap_or(0);
        let num_threads = self.tasks.thread_group_live_tasks(tg).unwrap_or(1).max(1);
        let fd_size = self.list_open_fds(thread, pid).len().max(64);
        let vm_size_kb = self.vm_size_bytes(thread, pid, &info) / 1024;
        let target_task = task.or_else(|| self.leader(thread, pid));
        let caps = target_task.map(|t| self.tasks.caps(t)).unwrap_or_default();
        let live_creds = target_task.and_then(|t| self.tasks.task_credentials_by_handle(thread, t));
        let uids = if info.uid != [0; 4] {
            info.uid
        } else if let Some(c) = live_creds {
            [c.ruid, c.euid, c.suid, c.fsuid]
        } else {
            info.uid
        };
        let gids = if info.gid != [0; 4] {
            info.gid
        } else if let Some(c) = live_creds {
            [c.rgid, c.egid, c.sgid, c.fsgid]
        } else {
            info.gid
        };
        let groups = target_task
            .map(|t| self.tasks.task_groups(t))
            .unwrap_or_default();
        let vm_rss_kb = info.vm_rss_bytes / 1024;

        let _ = writeln!(out, "Name:\t{comm}");
        let _ = writeln!(out, "Umask:\t0022");
        let _ = writeln!(out, "State:\t{state_ch} ({state_desc})");
        let _ = writeln!(out, "Tgid:\t{pid}");
        let _ = writeln!(out, "Ngid:\t0");
        let _ = writeln!(out, "Pid:\t{tid}");
        let _ = writeln!(out, "PPid:\t{ppid}");
        let _ = writeln!(out, "TracerPid:\t0");
        let _ = writeln!(
            out,
            "Uid:\t{}\t{}\t{}\t{}",
            uids[0], uids[1], uids[2], uids[3]
        );
        let _ = writeln!(
            out,
            "Gid:\t{}\t{}\t{}\t{}",
            gids[0], gids[1], gids[2], gids[3]
        );
        let _ = write!(out, "Groups:\t");
        for (idx, g) in groups.iter().enumerate() {
            if idx > 0 {
                let _ = write!(out, " ");
            }
            let _ = write!(out, "{g}");
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "FDSize:\t{fd_size}");
        let _ = writeln!(out, "VmSize:\t{vm_size_kb:>8} kB");
        let _ = writeln!(out, "VmRSS:\t{vm_rss_kb:>8} kB");
        let _ = writeln!(out, "Threads:\t{num_threads}");
        let _ = writeln!(out, "SigQ:\t0/65536");
        let _ = writeln!(out, "SigPnd:\t{:016x}", info.sig_pending);
        let _ = writeln!(out, "ShdPnd:\t{:016x}", info.sig_shared_pending);
        let _ = writeln!(out, "SigBlk:\t{:016x}", info.sig_blocked);
        let _ = writeln!(out, "SigIgn:\t{:016x}", info.sig_ignored);
        let _ = writeln!(out, "SigCgt:\t{:016x}", info.sig_caught);
        let _ = writeln!(out, "CapInh:\t{:016x}", caps.inheritable);
        let _ = writeln!(out, "CapPrm:\t{:016x}", caps.permitted);
        let _ = writeln!(out, "CapEff:\t{:016x}", caps.effective);
        let _ = writeln!(out, "CapBnd:\t{:016x}", caps.bounding);
        let _ = writeln!(out, "CapAmb:\t{:016x}", caps.ambient);
        let _ = writeln!(out, "Seccomp:\t0");
        Ok(())
    }

    pub(super) fn format_pid_status(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        self.format_task_status(thread, pid, pid, self.leader(thread, pid), out)
    }

    pub(super) fn format_pid_maps(
        &self,
        thread: &RegisteredThread,
        pid: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        if !self.is_pid_live(pid) {
            return Err(Errno::ESRCH);
        }
        let vmas = match self.live_named_vmas(thread, pid) {
            Some(live) => {
                let mut cache: HashMap<(u64, u64, &str), (bool, Option<String>)> = HashMap::new();
                live.iter()
                    .map(|named| self.resolve_proc_vma(thread, named, &mut cache))
                    .collect()
            }
            None => self.proc_info(pid).vmas,
        };
        for v in &vmas {
            format_maps_line(v, out);
        }
        Ok(())
    }

    pub(super) fn format_pid_limits(&self, pid: u32, out: &mut Vec<u8>) -> Result<(), Errno> {
        if !self.is_pid_live(pid) {
            return Err(Errno::ESRCH);
        }
        let lim = self.proc_info(pid).limits;
        let _ = writeln!(
            out,
            "{:<25} {:<20} {:<20} Units",
            "Limit", "Soft Limit", "Hard Limit"
        );
        let rows: [(&str, ProcRlimit, &str); 16] = [
            ("Max cpu time", lim.cpu, "seconds"),
            ("Max file size", lim.fsize, "bytes"),
            ("Max data size", lim.data, "bytes"),
            ("Max stack size", lim.stack, "bytes"),
            ("Max core file size", lim.core, "bytes"),
            ("Max resident set", lim.rss, "bytes"),
            ("Max processes", lim.nproc, "processes"),
            ("Max open files", lim.nofile, "files"),
            ("Max locked memory", lim.memlock, "bytes"),
            ("Max address space", lim.as_limit, "bytes"),
            ("Max file locks", lim.locks, "locks"),
            ("Max pending signals", lim.sigpending, "signals"),
            ("Max msgqueue size", lim.msgqueue, "bytes"),
            ("Max nice priority", lim.nice, ""),
            ("Max realtime priority", lim.rtprio, ""),
            ("Max realtime timeout", lim.rttime, "us"),
        ];
        for (name, r, units) in rows {
            let soft = match r.soft {
                Some(v) => v.to_string(),
                None => "unlimited".to_string(),
            };
            let hard = match r.hard {
                Some(v) => v.to_string(),
                None => "unlimited".to_string(),
            };
            if units.is_empty() {
                let _ = writeln!(out, "{name:<25} {soft:<20} {hard:<20}");
            } else {
                let _ = writeln!(out, "{name:<25} {soft:<20} {hard:<20} {units}");
            }
        }
        Ok(())
    }
}

/// Internal open flags use the x86-64 values; arm64 numbers four of them differently.
fn guest_open_flags(arch: ProcArch, flags: u32) -> u32 {
    const REMAP: [(u32, u32); 4] = [
        (0o040000, 0o200000),
        (0o100000, 0o400000),
        (0o200000, 0o040000),
        (0o400000, 0o100000),
    ];
    if arch == ProcArch::X86_64 {
        return flags;
    }
    REMAP.iter().fold(flags & !0o740000, |acc, &(x86, arm)| {
        if flags & x86 != 0 { acc | arm } else { acc }
    })
}

fn describe_file_description(
    vfs: &Vfs,
    thread: &RegisteredThread,
    file_h: rvisor_kernel_table::Handle<rvisor_kernel_core::kind::FileDescription>,
) -> Option<String> {
    let meta = {
        let pin = thread.pin();
        vfs.file_table().meta_lockfree(&pin, file_h)?
    };
    let kind = FileKind::from_raw(meta.kind);
    if kind == FileKind::PTY_MASTER {
        return Some("/dev/ptmx".to_string());
    }
    if kind == FileKind::PTY_SLAVE {
        return Some(format!("/dev/pts/{}", meta.backend_aux));
    }
    if meta.mount.is_valid()
        && meta.dentry.is_valid()
        && let Some(mut path) = vfs
            .mounts()
            .resolve_dentry_path(thread, meta.mount, meta.dentry)
    {
        let is_deleted = vfs
            .mounts()
            .get_fs_for_thread(thread, meta.mount)
            .is_some_and(|fs| {
                let pin = thread.pin();
                fs.dentry_pin_word(&pin, meta.dentry)
                    .is_some_and(|w| (w & (DENTRY_FLAG_UNLINKED | DENTRY_FLAG_DEAD)) != 0)
            });
        if is_deleted {
            path.push_str(" (deleted)");
        }
        return Some(path);
    }
    Some(match kind {
        FileKind::PIPE => format!("pipe:[{}]", meta.backend_id),
        FileKind::EVENTFD => "anon_inode:[eventfd]".to_string(),
        FileKind::EPOLL => "anon_inode:[eventpoll]".to_string(),
        FileKind::TIMERFD => "anon_inode:[timerfd]".to_string(),
        FileKind::SIGNALFD => "anon_inode:[signalfd]".to_string(),
        FileKind::MEMFD => format!("/memfd:anon-{}", meta.backend_id),
        FileKind::UNIX_SOCKET | FileKind::INET_SOCKET | FileKind::NETLINK_SOCKET => {
            format!("socket:[{}]", file_h.to_u64().max(1))
        }
        _ => format!("anon_inode:[kind-{}]", meta.kind),
    })
}

// ---------------------------------------------------------------------------
// `AttrOps` implementations for system & per-PID virtual files
// ---------------------------------------------------------------------------
