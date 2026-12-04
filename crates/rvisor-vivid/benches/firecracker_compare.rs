//! Isolated Vivid vs Firecracker comparison benchmark on x86-64 Linux KVM
//! (`docs/designs/vivid-machine.md` §5, #1388).
//!
//! Compares Vivid and Firecracker on the same host, guest kernel (`vmlinux`), root filesystem
//! (`rootfs.ext4`), memory size, vCPU count, and workload across:
//! - boot to first successful exec
//! - exec latency (`/bin/true`)
//! - pause duration, snapshot size, and warm/cold restore to useful work (with page-cache
//!   residency verification per #2097)
//! - idle and active host RAM per VM (`/proc/<pid>/smaps_rollup` and `/proc/<pid>/status`)
//! - virtio-blk sequential throughput, 4 KiB direct I/O latency, and host VMM CPU
//!
//! Both VMMs run in fresh isolated child processes per trial (Vivid via `--vivid-worker` on
//! `current_exe()`, Firecracker via the `--firecracker <path>` binary) so RSS/PSS, `/proc/<pid>/io`,
//! and `/proc/<pid>/stat` CPU accounting are strictly comparable.
//!
//! Run in an optimised build with:
//! `RVISOR_VIVID_FIXTURE=<dir> cargo bench -p rvisor-vivid --bench firecracker_compare -- --firecracker <path>`

#![forbid(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("firecracker_compare: requires x86-64 Linux");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::main_entry();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::fs::{self, File, OpenOptions};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::Kvm;
    use rvisor_protocol::vivid_agent::Client;
    use rvisor_protocol::{WardenExec, WardenExecResult};
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::console;
    use rvisor_vivid::ram_image::RamPiece;
    use rvisor_vivid::x86_64::{ConsoleConfig, ExtraDevices, MachineConfig, X86_64Machine};

    const DEFAULT_TRIALS: usize = 5;
    const DEFAULT_EXEC_ITERS: usize = 50;
    const DEFAULT_RAM_MIB: u64 = 256;
    const SCRATCH_DISK_MIB: u64 = 64;
    const ACTIVE_TOUCH_MIB: u64 = 32;
    const BLK_SEQ_MIB: u64 = 64;
    const BLK_LAT_OPS: u64 = 1024;
    const CONSOLE_OUT_CAP: usize = 1024 * 1024;
    const CONSOLE_IN_CAP: usize = 16 * 1024;
    const BLOCK_QUEUE_SIZE: u16 = 256;
    const BOOT_TIMEOUT: Duration = Duration::from_secs(30);
    const CMD_TIMEOUT: Duration = Duration::from_secs(30);
    const SOCKET_WAIT: Duration = Duration::from_secs(10);

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(base: &Path, tag: &str) -> Self {
            let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "rvisor-vivid-fc-cmp-{tag}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ChildGuard {
        child: Option<Child>,
    }

    impl ChildGuard {
        fn new(child: Child) -> Self {
            Self { child: Some(child) }
        }

        fn pid(&self) -> u32 {
            self.child.as_ref().expect("child present").id()
        }

        fn child_mut(&mut self) -> &mut Child {
            self.child.as_mut().expect("child present")
        }

        fn stop_and_wait(&mut self) {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            self.stop_and_wait();
        }
    }

    #[derive(Clone)]
    struct Config {
        firecracker: Option<PathBuf>,
        fixture: PathBuf,
        trials: usize,
        exec_iters: usize,
        ram_mib: u64,
        workdir: PathBuf,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct ProcMem {
        pss_kib: u64,
        pss_anon_kib: u64,
        pss_file_kib: u64,
        pss_shmem_kib: u64,
        rss_kib: u64,
        vm_hwm_kib: u64,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct ProcIo {
        rchar: u64,
        read_bytes: u64,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct RestoreMetrics {
        restore_call_ms: f64,
        restore_to_work_ms: f64,
        post_pss_kib: u64,
        post_rss_kib: u64,
        io_rchar: u64,
        io_read_bytes: u64,
        mem_res_pct: f64,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct BlkMetrics {
        seq_write_mib_s: f64,
        seq_write_cpu_ms: f64,
        seq_read_mib_s: f64,
        seq_read_cpu_ms: f64,
        lat_write_4k_us: f64,
        lat_write_cpu_ms: f64,
        lat_read_4k_us: f64,
        lat_read_cpu_ms: f64,
    }

    #[derive(Clone, Debug, Default)]
    struct FullTrial {
        boot_to_ready_ms: f64,
        boot_to_exec_ms: f64,
        exec_us: Vec<f64>,
        idle_mem: ProcMem,
        active_mem: ProcMem,
        blk: BlkMetrics,
        pause_ms: f64,
        snap_ms: f64,
        state_bytes: u64,
        ram_logical_bytes: u64,
        ram_alloc_bytes: u64,
        warm: RestoreMetrics,
        cold: RestoreMetrics,
    }

    #[derive(Clone, Debug, Default)]
    struct AgentTrial {
        boot_to_hello_ms: f64,
        boot_to_exec_ms: f64,
        exec_us: Vec<f64>,
        idle_mem: ProcMem,
    }

    pub(super) fn main_entry() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.first().is_some_and(|a| a == "--vivid-worker") {
            worker::run(&args[1..]);
            return;
        }
        driver::run(&args);
    }

    fn read_proc_mem(pid: u32) -> ProcMem {
        let mut out = ProcMem::default();
        if let Ok(rollup) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            for line in rollup.lines() {
                if let Some(val) = parse_kib_field(line, "Pss:") {
                    out.pss_kib = val;
                } else if let Some(val) = parse_kib_field(line, "Pss_Anon:") {
                    out.pss_anon_kib = val;
                } else if let Some(val) = parse_kib_field(line, "Pss_File:") {
                    out.pss_file_kib = val;
                } else if let Some(val) = parse_kib_field(line, "Pss_Shmem:") {
                    out.pss_shmem_kib = val;
                } else if let Some(val) = parse_kib_field(line, "Rss:") {
                    out.rss_kib = val;
                }
            }
        }
        if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) {
            for line in status.lines() {
                if let Some(val) = parse_kib_field(line, "VmHWM:") {
                    out.vm_hwm_kib = val;
                } else if out.rss_kib == 0
                    && let Some(val) = parse_kib_field(line, "VmRSS:")
                {
                    out.rss_kib = val;
                }
            }
        }
        out
    }

    fn parse_kib_field(line: &str, prefix: &str) -> Option<u64> {
        let rest = line.strip_prefix(prefix)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    }

    fn read_proc_io(pid: u32) -> ProcIo {
        let mut out = ProcIo::default();
        if let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/io")) {
            for line in raw.lines() {
                if let Some(rest) = line.strip_prefix("rchar:") {
                    out.rchar = rest.trim().parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("read_bytes:") {
                    out.read_bytes = rest.trim().parse().unwrap_or(0);
                }
            }
        }
        out
    }

    /// Reads total user + system CPU ticks for `pid` from `/proc/<pid>/stat`.
    fn read_proc_cpu_ticks(pid: u32) -> u64 {
        let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return 0;
        };
        let Some(rparen) = raw.rfind(')') else {
            return 0;
        };
        // Fields after ") " start at field 3 (state); utime is field 14 (index 11),
        // stime is field 15 (index 12).
        let fields: Vec<&str> = raw[rparen + 2..].split_whitespace().collect();
        let utime = fields
            .get(11)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let stime = fields
            .get(12)
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        utime.saturating_add(stime)
    }

    fn detect_clk_tck() -> f64 {
        Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|&v| v > 0.0)
            .unwrap_or(100.0)
    }

    fn detect_fs_type(dir: &Path) -> String {
        let Ok(canon) = fs::canonicalize(dir) else {
            return String::from("unknown");
        };
        let target = canon.to_string_lossy();
        let Ok(mountinfo) = fs::read_to_string("/proc/self/mountinfo") else {
            return String::from("unknown");
        };
        let mut best_len = 0usize;
        let mut best_fs = String::from("unknown");
        for line in mountinfo.lines() {
            let Some((left, right)) = line.split_once(" - ") else {
                continue;
            };
            let Some(mount_point) = left.split_whitespace().nth(4) else {
                continue;
            };
            let Some(fs_type) = right.split_whitespace().next() else {
                continue;
            };
            let matches = if mount_point == "/" {
                target.starts_with('/')
            } else {
                target.as_ref() == mount_point
                    || target
                        .strip_prefix(mount_point)
                        .is_some_and(|rest| rest.starts_with('/'))
            };
            if matches && mount_point.len() >= best_len {
                best_len = mount_point.len();
                best_fs = fs_type.to_owned();
            }
        }
        best_fs
    }

    fn warm_page_cache(path: &Path) {
        let mut f = File::open(path).expect("open file to warm page cache");
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).expect("read to warm page cache");
            if n == 0 {
                break;
            }
        }
    }

    /// Syncs and evicts `path` from the host page cache via GNU coreutils `dd iflag=nocache`
    /// (`posix_fadvise(..., POSIX_FADV_DONTNEED)`) without requiring `unsafe` or root.
    fn evict_page_cache(path: &Path) {
        if let Ok(f) = OpenOptions::new().read(true).open(path) {
            let _ = f.sync_all();
        }
        let mut if_arg = std::ffi::OsString::from("if=");
        if_arg.push(path.as_os_str());
        let status = Command::new("dd")
            .arg(if_arg)
            .args(["of=/dev/null", "bs=4M", "iflag=nocache", "count=0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("spawn dd iflag=nocache");
        assert!(
            status.success(),
            "dd iflag=nocache failed on {}",
            path.display()
        );
    }

    /// Samples resident page-cache bytes for `path` (#2097) using `fincore` if available,
    /// falling back to `python3` invoking Linux 6.5+ `cachestat(2)` (x86-64 syscall 451).
    fn sample_resident_bytes(path: &Path) -> Option<u64> {
        if let Ok(out) = Command::new("fincore")
            .args(["--bytes", "--noheadings", "--output", "RES"])
            .arg(path)
            .output()
            && out.status.success()
            && let Ok(text) = String::from_utf8(out.stdout)
            && let Some(bytes) = text.split_whitespace().next().and_then(|s| s.parse().ok())
        {
            return Some(bytes);
        }

        const PY_CACHESTAT: &str = "\
import sys, os, ctypes
libc = ctypes.CDLL('libc.so.6', use_errno=True)
class R(ctypes.Structure):
    _fields_ = [('off', ctypes.c_uint64), ('len', ctypes.c_uint64)]
class C(ctypes.Structure):
    _fields_ = [('nr_cache', ctypes.c_uint64), ('nr_dirty', ctypes.c_uint64),
                ('nr_writeback', ctypes.c_uint64), ('nr_evicted', ctypes.c_uint64),
                ('nr_recently_evicted', ctypes.c_uint64)]
fd = os.open(sys.argv[1], os.O_RDONLY)
r, c = R(0, 0), C()
rc = libc.syscall(451, fd, ctypes.byref(r), ctypes.byref(c), 0)
os.close(fd)
if rc != 0:
    sys.exit(1)
print(c.nr_cache * os.sysconf('SC_PAGE_SIZE'))
";
        let out = Command::new("python3")
            .args(["-c", PY_CACHESTAT])
            .arg(path)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout).ok()?.trim().parse().ok()
    }

    fn resident_pct(path: &Path) -> f64 {
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return 0.0;
        }
        match sample_resident_bytes(path) {
            Some(res) => (res as f64 / len as f64) * 100.0,
            None => f64::NAN,
        }
    }

    /// Parses BusyBox `dd` output `... copied, <secs> seconds, ...`.
    fn parse_dd_seconds(output: &str) -> Option<f64> {
        let (_, tail) = output.rsplit_once("copied, ")?;
        let (secs_str, _) = tail.split_once(" seconds")?;
        secs_str.trim().parse::<f64>().ok()
    }

    fn percentile_f64(values: &[f64], p: f64) -> f64 {
        if values.is_empty() {
            return f64::NAN;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn median_f64(values: &[f64]) -> f64 {
        if values.is_empty() {
            return f64::NAN;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        if !n.is_multiple_of(2) {
            sorted[n / 2]
        } else {
            0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
        }
    }

    fn min_max_f64(values: &[f64]) -> (f64, f64) {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for &v in values {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        (lo, hi)
    }

    fn median_u64(values: &[u64]) -> u64 {
        if values.is_empty() {
            return 0;
        }
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        if !n.is_multiple_of(2) {
            sorted[n / 2]
        } else {
            sorted[n / 2 - 1].midpoint(sorted[n / 2])
        }
    }

    fn min_max_u64(values: &[u64]) -> (u64, u64) {
        let mut lo = u64::MAX;
        let mut hi = 0u64;
        for &v in values {
            lo = lo.min(v);
            hi = hi.max(v);
        }
        (lo, hi)
    }

    fn connect_with_retry(sock_path: &Path, deadline: Instant) -> UnixStream {
        loop {
            match UnixStream::connect(sock_path) {
                Ok(s) => return s,
                Err(_) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(err) => panic!("failed to connect to {}: {err}", sock_path.display()),
            }
        }
    }

    // -----------------------------------------------------------------------
    // Vivid child worker subprocess (`--vivid-worker`)
    // -----------------------------------------------------------------------
    mod worker {
        use super::*;

        fn open_block(path: &Path) -> Block<Box<dyn BlockBackend>> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
            let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
            Block::new(
                Box::new(backend) as Box<dyn BlockBackend>,
                false,
                BLOCK_QUEUE_SIZE,
            )
            .expect("Block::new")
        }

        fn make_shell_config(
            ram_bytes: u64,
            rootfs: &Path,
            scratch: Option<&Path>,
        ) -> MachineConfig {
            let extra_disks = scratch.map(|p| vec![open_block(p)]).unwrap_or_default();
            MachineConfig {
                ram_bytes,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("quiet init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: CONSOLE_OUT_CAP,
                    input_capacity: CONSOLE_IN_CAP,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(open_block(rootfs)),
                output_capacity: 64 * 1024,
                agent_channel: None,
                extra: ExtraDevices {
                    disks: extra_disks,
                    ..Default::default()
                },
            }
        }

        fn make_agent_config(ram_bytes: u64, rootfs: &Path) -> MachineConfig {
            MachineConfig {
                ram_bytes,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from(
                    "quiet init=/sbin/rvisor-vivid-agent rvisor.agent=/dev/hvc1",
                ),
                console: ConsoleConfig {
                    output_capacity: CONSOLE_OUT_CAP,
                    input_capacity: CONSOLE_IN_CAP,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(open_block(rootfs)),
                output_capacity: 64 * 1024,
                agent_channel: Some(Default::default()),
                extra: Default::default(),
            }
        }

        fn write_all_console(machine: &X86_64Machine, data: &[u8], deadline: Instant) {
            let mut off = 0usize;
            while off < data.len() {
                let n = machine.write_console_input(&data[off..]);
                if n > 0 {
                    off += n;
                } else {
                    assert!(Instant::now() < deadline, "timed out writing console input");
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }

        /// Waits for `marker` appearing at or after `cursor` in the console snapshot using
        /// `ConsoleOutput`'s condition-variable wakeups, returning
        /// `(slice_between_cursor_and_marker, new_cursor)`.
        fn wait_console_marker(
            machine: &X86_64Machine,
            cursor: usize,
            marker: &[u8],
            deadline: Instant,
        ) -> (String, usize) {
            let out = machine.console_output();
            if !out.wait_for(marker, deadline) {
                let snap = out.snapshot();
                let tail_start = snap.len().saturating_sub(2048);
                panic!(
                    "timed out waiting for marker {:?}\n--- hvc0 tail ---\n{}",
                    String::from_utf8_lossy(marker),
                    String::from_utf8_lossy(&snap[tail_start..])
                );
            }
            let snap = out.snapshot();
            let start = cursor.min(snap.len());
            let slice = &snap[start..];
            let pos = slice
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap_or_else(|| {
                    panic!(
                        "marker {:?} found before cursor {cursor}",
                        String::from_utf8_lossy(marker)
                    )
                });
            let segment = String::from_utf8_lossy(&slice[..pos]).into_owned();
            (segment, start + pos + marker.len())
        }

        pub(super) fn run(args: &[String]) {
            let mut sock_path: Option<PathBuf> = None;
            let mut ram_mib = DEFAULT_RAM_MIB;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--sock" => {
                        i += 1;
                        sock_path = Some(PathBuf::from(&args[i]));
                    }
                    "--ram-mib" => {
                        i += 1;
                        ram_mib = args[i].parse().expect("valid --ram-mib");
                    }
                    other => panic!("unknown worker arg: {other}"),
                }
                i += 1;
            }
            let sock_path = sock_path.expect("--sock required");
            let ram_bytes = ram_mib * 1024 * 1024;
            let listener = UnixListener::bind(&sock_path).expect("bind worker socket");
            let (stream, _) = listener.accept().expect("accept driver connection");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut writer = stream;

            let mut machine: Option<X86_64Machine> = None;
            let mut agent_client: Option<Client<UnixStream, UnixStream>> = None;
            let mut console_cursor = 0usize;
            let mut line = String::new();

            loop {
                line.clear();
                let n = reader.read_line(&mut line).expect("read command");
                if n == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                let mut parts = trimmed.splitn(2, ' ');
                let cmd = parts.next().unwrap_or("");
                let rest = parts.next().unwrap_or("");

                match cmd {
                    "BOOT_SHELL" => {
                        // BOOT_SHELL <vmlinux>|<rootfs>|<scratch>
                        let paths: Vec<&str> = rest.split('|').collect();
                        let vmlinux = Path::new(paths[0]);
                        let rootfs = Path::new(paths[1]);
                        let scratch = Path::new(paths[2]);
                        let mut kernel = File::open(vmlinux).expect("open vmlinux");
                        let cfg = make_shell_config(ram_bytes, rootfs, Some(scratch));
                        let t0 = Instant::now();
                        let m = X86_64Machine::start(cfg, &mut kernel).expect("start vivid");
                        let (_, cur) =
                            wait_console_marker(&m, 0, b"VIVID-FIXTURE-READY", t0 + BOOT_TIMEOUT);
                        let ready_ms = t0.elapsed().as_secs_f64() * 1e3;
                        write_all_console(
                            &m,
                            b"stty -echo; /bin/true && echo FIRST'_'OK\n",
                            Instant::now() + CMD_TIMEOUT,
                        );
                        let (_, cur2) =
                            wait_console_marker(&m, cur, b"FIRST_OK", Instant::now() + CMD_TIMEOUT);
                        let exec_ms = t0.elapsed().as_secs_f64() * 1e3;
                        console_cursor = cur2;
                        machine = Some(m);
                        writeln!(writer, "OK {ready_ms:.6} {exec_ms:.6}").expect("write reply");
                    }
                    "BOOT_AGENT" => {
                        // BOOT_AGENT <vmlinux>|<rootfs>
                        let paths: Vec<&str> = rest.split('|').collect();
                        let vmlinux = Path::new(paths[0]);
                        let rootfs = Path::new(paths[1]);
                        let mut kernel = File::open(vmlinux).expect("open vmlinux");
                        let cfg = make_agent_config(ram_bytes, rootfs);
                        let t0 = Instant::now();
                        let prepared =
                            X86_64Machine::build(cfg, &mut kernel).expect("build vivid agent");
                        let sock = prepared.take_agent_channel().expect("agent channel");
                        sock.set_read_timeout(Some(BOOT_TIMEOUT)).unwrap();
                        sock.set_write_timeout(Some(BOOT_TIMEOUT)).unwrap();
                        let m = prepared.start().expect("start vivid agent");
                        assert!(
                            m.wait_console(b"serving on /dev/hvc1", t0 + BOOT_TIMEOUT),
                            "agent did not print serving banner"
                        );
                        let mut client =
                            Client::hello(sock.try_clone().unwrap(), sock).expect("agent hello");
                        let hello_ms = t0.elapsed().as_secs_f64() * 1e3;
                        let res = client
                            .exec(WardenExec {
                                argv: vec![String::from("/bin/true")],
                                env: Vec::new(),
                                workdir: None,
                                timeout_ms: 10_000,
                            })
                            .expect("first agent exec");
                        assert_eq!(
                            res,
                            WardenExecResult::Exited {
                                exit_code: 0,
                                stdout: Vec::new(),
                                stderr: Vec::new(),
                            }
                        );
                        let exec_ms = t0.elapsed().as_secs_f64() * 1e3;
                        machine = Some(m);
                        agent_client = Some(client);
                        writeln!(writer, "OK {hello_ms:.6} {exec_ms:.6}").expect("write reply");
                    }
                    "AGENT_EXEC" => {
                        let client = agent_client.as_mut().expect("agent client");
                        let t0 = Instant::now();
                        let res = client
                            .exec(WardenExec {
                                argv: vec![String::from("/bin/true")],
                                env: Vec::new(),
                                workdir: None,
                                timeout_ms: 10_000,
                            })
                            .expect("agent exec");
                        let us = t0.elapsed().as_secs_f64() * 1e6;
                        assert_eq!(
                            res,
                            WardenExecResult::Exited {
                                exit_code: 0,
                                stdout: Vec::new(),
                                stderr: Vec::new(),
                            }
                        );
                        writeln!(writer, "OK {us:.3}").expect("write reply");
                    }
                    "RUN_CMD" => {
                        // RUN_CMD <marker>|<shell_cmd>
                        let (marker, shell_cmd) = rest.split_once('|').expect("RUN_CMD format");
                        let m = machine.as_ref().expect("machine running");
                        let t0 = Instant::now();
                        let payload = format!("{shell_cmd}\n");
                        write_all_console(m, payload.as_bytes(), Instant::now() + CMD_TIMEOUT);
                        let (seg, next_cur) = wait_console_marker(
                            m,
                            console_cursor,
                            marker.as_bytes(),
                            Instant::now() + CMD_TIMEOUT,
                        );
                        let us = t0.elapsed().as_secs_f64() * 1e6;
                        console_cursor = next_cur;
                        let dd_str = parse_dd_seconds(&seg)
                            .map(|s| format!("{s:.9}"))
                            .unwrap_or_else(|| String::from("none"));
                        writeln!(writer, "OK {us:.3} {dd_str}").expect("write reply");
                    }
                    "PAUSE" => {
                        let m = machine.as_mut().expect("machine running");
                        let t0 = Instant::now();
                        m.pause().expect("pause vivid");
                        let pause_ms = t0.elapsed().as_secs_f64() * 1e3;
                        writeln!(writer, "OK {pause_ms:.6}").expect("write reply");
                    }
                    "SNAPSHOT" => {
                        // SNAPSHOT <state_path>|<ram_path>
                        let (state_path, ram_path) = rest.split_once('|').expect("SNAPSHOT format");
                        let m = machine.as_ref().expect("machine paused");
                        let t0 = Instant::now();
                        let state = m.save_state().expect("save_state");
                        fs::write(state_path, &state).expect("write state");
                        let mut ram_file = File::create(ram_path).expect("create ram file");
                        m.save_ram(&mut ram_file).expect("save_ram");
                        ram_file.sync_all().expect("sync ram file");
                        let snap_ms = t0.elapsed().as_secs_f64() * 1e3;
                        let meta = fs::metadata(ram_path).expect("stat ram file");
                        let ram_logical = meta.len();
                        let ram_alloc = meta.blocks() * 512;
                        writeln!(
                            writer,
                            "OK {snap_ms:.6} {} {ram_logical} {ram_alloc}",
                            state.len()
                        )
                        .expect("write reply");
                    }
                    "RESTORE_SHELL" => {
                        // RESTORE_SHELL <state_path>|<ram_path>|<rootfs>|<scratch>
                        let paths: Vec<&str> = rest.split('|').collect();
                        let state_path = Path::new(paths[0]);
                        let ram_path = Path::new(paths[1]);
                        let rootfs = Path::new(paths[2]);
                        let scratch = Path::new(paths[3]);
                        let t0 = Instant::now();
                        let state = fs::read(state_path).expect("read state");
                        let ram_file = File::open(ram_path).expect("open ram file");
                        let pieces = [RamPiece {
                            image_offset: 0,
                            file: ram_file.as_fd(),
                            file_offset: 0,
                            len: ram_bytes,
                        }];
                        let cfg = make_shell_config(ram_bytes, rootfs, Some(scratch));
                        let prepared = X86_64Machine::restore_mapped(cfg, &state, &pieces)
                            .expect("restore_mapped");
                        let m = prepared.start().expect("start restored vivid");
                        let restore_ms = t0.elapsed().as_secs_f64() * 1e3;
                        console_cursor = 0;
                        machine = Some(m);
                        writeln!(writer, "OK {restore_ms:.6}").expect("write reply");
                    }
                    "STOP" => {
                        if let Some(mut m) = machine.take() {
                            let _ = m.stop();
                        }
                        let _ = writeln!(writer, "OK");
                        break;
                    }
                    other => panic!("unknown worker command: {other}"),
                }
            }
            if let Some(mut m) = machine.take() {
                let _ = m.stop();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Firecracker client helpers
    // -----------------------------------------------------------------------
    struct FcVm {
        guard: ChildGuard,
        sock_path: PathBuf,
        stdin: std::process::ChildStdin,
        rx: Receiver<Vec<u8>>,
        buf: Vec<u8>,
        cursor: usize,
    }

    impl FcVm {
        fn spawn(fc_bin: &Path, sock_path: &Path) -> Self {
            let mut child = Command::new(fc_bin)
                .args(["--api-sock"])
                .arg(sock_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap_or_else(|e| panic!("spawn firecracker {}: {e}", fc_bin.display()));
            let stdin = child.stdin.take().expect("fc stdin");
            let mut stdout = child.stdout.take().expect("fc stdout");
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let mut chunk = [0u8; 8192];
                loop {
                    match stdout.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(chunk[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let deadline = Instant::now() + SOCKET_WAIT;
            while !sock_path.exists() {
                assert!(
                    Instant::now() < deadline,
                    "firecracker socket {} did not appear",
                    sock_path.display()
                );
                thread::sleep(Duration::from_millis(1));
            }
            Self {
                guard: ChildGuard::new(child),
                sock_path: sock_path.to_path_buf(),
                stdin,
                rx,
                buf: Vec::with_capacity(65536),
                cursor: 0,
            }
        }

        fn pid(&self) -> u32 {
            self.guard.pid()
        }

        fn api(&self, method: &str, path: &str, body: &str) {
            let mut stream = connect_with_retry(&self.sock_path, Instant::now() + SOCKET_WAIT);
            stream.set_read_timeout(Some(CMD_TIMEOUT)).unwrap();
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).expect("write fc api req");
            let mut resp = [0u8; 4096];
            let n = stream.read(&mut resp).expect("read fc api resp");
            let text = String::from_utf8_lossy(&resp[..n]);
            let status_line = text.lines().next().unwrap_or("");
            assert!(
                status_line.contains(" 204") || status_line.contains(" 200"),
                "Firecracker API {method} {path} failed: {text}"
            );
        }

        fn wait_marker(&mut self, marker: &[u8], deadline: Instant) -> String {
            loop {
                while let Ok(chunk) = self.rx.try_recv() {
                    self.buf.extend_from_slice(&chunk);
                }
                let slice = &self.buf[self.cursor..];
                if let Some(pos) = slice.windows(marker.len()).position(|w| w == marker) {
                    let seg = String::from_utf8_lossy(&slice[..pos]).into_owned();
                    self.cursor += pos + marker.len();
                    return seg;
                }
                let now = Instant::now();
                if now >= deadline {
                    let tail = &self.buf[self.buf.len().saturating_sub(2048)..];
                    panic!(
                        "Firecracker timed out waiting for {:?}\n--- ttyS0 tail ---\n{}",
                        String::from_utf8_lossy(marker),
                        String::from_utf8_lossy(tail)
                    );
                }
                let rem = (deadline - now).min(Duration::from_millis(5));
                if let Ok(chunk) = self.rx.recv_timeout(rem) {
                    self.buf.extend_from_slice(&chunk);
                }
            }
        }

        fn run_cmd(&mut self, cmd: &str, marker: &str, deadline: Instant) -> (f64, String) {
            let t0 = Instant::now();
            writeln!(self.stdin, "{cmd}").expect("write fc stdin");
            self.stdin.flush().expect("flush fc stdin");
            let seg = self.wait_marker(marker.as_bytes(), deadline);
            (t0.elapsed().as_secs_f64() * 1e6, seg)
        }

        fn stop(mut self) {
            self.guard.stop_and_wait();
        }
    }

    // -----------------------------------------------------------------------
    // Vivid client wrapper (talks to `--vivid-worker` child process)
    // -----------------------------------------------------------------------
    struct VividClient {
        guard: ChildGuard,
        reader: BufReader<UnixStream>,
        writer: UnixStream,
    }

    impl VividClient {
        fn spawn(sock_path: &Path, ram_mib: u64) -> Self {
            let exe = std::env::current_exe().expect("current_exe");
            let child = Command::new(exe)
                .args(["--vivid-worker", "--sock"])
                .arg(sock_path)
                .args(["--ram-mib", &ram_mib.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn vivid worker");
            let stream = connect_with_retry(sock_path, Instant::now() + SOCKET_WAIT);
            stream.set_read_timeout(Some(BOOT_TIMEOUT * 2)).unwrap();
            let reader = BufReader::new(stream.try_clone().expect("clone vivid stream"));
            Self {
                guard: ChildGuard::new(child),
                reader,
                writer: stream,
            }
        }

        fn pid(&self) -> u32 {
            self.guard.pid()
        }

        fn rpc(&mut self, req: &str) -> String {
            writeln!(self.writer, "{req}").expect("write worker rpc");
            self.writer.flush().expect("flush worker rpc");
            let mut resp = String::new();
            let n = self.reader.read_line(&mut resp).expect("read worker reply");
            assert!(n > 0, "vivid worker closed socket unexpectedly on {req}");
            let trimmed = resp.trim_end_matches(['\r', '\n']);
            let rest = trimmed
                .strip_prefix("OK")
                .unwrap_or_else(|| panic!("vivid worker error on {req}: {trimmed}"));
            rest.trim().to_owned()
        }

        fn stop(mut self) {
            let _ = writeln!(self.writer, "STOP");
            let _ = self.writer.flush();
            let _ = self.guard.child_mut().wait();
            self.guard.child = None;
        }
    }

    // -----------------------------------------------------------------------
    // Driver
    // -----------------------------------------------------------------------
    mod driver {
        use super::*;

        fn parse_config(args: &[String]) -> Config {
            let mut firecracker = std::env::var_os("RVISOR_FIRECRACKER_BIN").map(PathBuf::from);
            let mut fixture = std::env::var_os("RVISOR_VIVID_FIXTURE")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid")
                });
            let mut trials = std::env::var("RVISOR_VIVID_TRIALS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(DEFAULT_TRIALS);
            let mut exec_iters = DEFAULT_EXEC_ITERS;
            let mut ram_mib = DEFAULT_RAM_MIB;
            let mut workdir = std::env::temp_dir();

            let mut i = 0;
            while i < args.len() {
                if args[i] == "--bench" {
                    i += 1;
                    continue;
                }
                let (flag, val) = if let Some((k, v)) = args[i].split_once('=') {
                    (k.to_owned(), v.to_owned())
                } else {
                    let k = args[i].clone();
                    i += 1;
                    assert!(i < args.len(), "{k} requires a value");
                    (k, args[i].clone())
                };
                match flag.as_str() {
                    "--firecracker" => firecracker = Some(PathBuf::from(val)),
                    "--fixture" => fixture = PathBuf::from(val),
                    "--trials" => trials = val.parse().expect("valid --trials"),
                    "--exec-iters" => exec_iters = val.parse().expect("valid --exec-iters"),
                    "--ram-mib" => ram_mib = val.parse().expect("valid --ram-mib"),
                    "--workdir" => workdir = PathBuf::from(val),
                    other => panic!(
                        "unrecognized argument {other} (supported: --firecracker, --fixture, --trials, --exec-iters, --ram-mib, --workdir)"
                    ),
                }
                i += 1;
            }
            assert!(trials >= 1, "--trials must be >= 1");
            assert!(exec_iters >= 1, "--exec-iters must be >= 1");
            Config {
                firecracker,
                fixture,
                trials,
                exec_iters,
                ram_mib,
                workdir,
            }
        }

        fn firecracker_version(bin: &Path) -> String {
            let out = Command::new(bin)
                .arg("--version")
                .output()
                .unwrap_or_else(|e| panic!("run {} --version: {e}", bin.display()));
            assert!(out.status.success(), "firecracker --version failed");
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("unknown")
                .trim()
                .to_owned()
        }

        fn prepare_scratch(path: &Path) {
            let f = File::create(path).expect("create scratch disk");
            f.set_len(SCRATCH_DISK_MIB * 1024 * 1024)
                .expect("truncate scratch disk");
        }

        fn run_vivid_shell_trial(cfg: &Config, trial: usize, clk_tck: f64) -> FullTrial {
            let dir = TempDir::new(&cfg.workdir, &format!("vivid-t{trial}"));
            let vmlinux = cfg.fixture.join("vmlinux");
            let rootfs = dir.path().join("rootfs.ext4");
            let rootfs_snap = dir.path().join("rootfs.snap.ext4");
            let scratch = dir.path().join("scratch.raw");
            let state_path = dir.path().join("vmstate");
            let ram_path = dir.path().join("mem");
            fs::copy(cfg.fixture.join("rootfs.ext4"), &rootfs).expect("copy rootfs");
            prepare_scratch(&scratch);

            let sock = dir.path().join("vivid.sock");
            let t0 = Instant::now();
            let mut vc = VividClient::spawn(&sock, cfg.ram_mib);
            let reply = vc.rpc(&format!(
                "BOOT_SHELL {}|{}|{}",
                vmlinux.display(),
                rootfs.display(),
                scratch.display()
            ));
            let boot_to_exec_ms = t0.elapsed().as_secs_f64() * 1e3;
            let nums: Vec<f64> = reply
                .split_whitespace()
                .map(|s| s.parse::<f64>().unwrap())
                .collect();
            let boot_to_ready_ms = boot_to_exec_ms - (nums[1] - nums[0]);

            // Exec latency
            let mut exec_us = Vec::with_capacity(cfg.exec_iters);
            for i in 0..cfg.exec_iters {
                let marker = format!("EXEC_{i}_OK");
                let r = vc.rpc(&format!(
                    "RUN_CMD {marker}|/bin/true && echo EXEC'_'{}'_'OK",
                    i
                ));
                let us: f64 = r.split_whitespace().next().unwrap().parse().unwrap();
                exec_us.push(us);
            }

            // Idle RAM
            thread::sleep(Duration::from_millis(100));
            let idle_mem = read_proc_mem(vc.pid());

            // Active RAM: dirty 32 MiB in guest /tmp tmpfs
            let _ = vc.rpc(&format!(
                "RUN_CMD ACT_OK|dd if=/dev/urandom of=/tmp/active.bin bs=1M count={ACTIVE_TOUCH_MIB} status=none && echo ACT'_'OK"
            ));
            let active_mem = read_proc_mem(vc.pid());

            // Virtio-blk benchmarks on /dev/vdb
            let blk = {
                let mut b = BlkMetrics::default();
                let c0 = read_proc_cpu_ticks(vc.pid());
                let r = vc.rpc(&format!(
                    "RUN_CMD BLKW_OK|dd if=/dev/zero of=/dev/vdb bs=1M count={BLK_SEQ_MIB} oflag=direct conv=fsync 2>&1; echo BLKW'_'OK"
                ));
                let c1 = read_proc_cpu_ticks(vc.pid());
                let dd_s: f64 = r.split_whitespace().nth(1).unwrap().parse().unwrap();
                b.seq_write_mib_s = BLK_SEQ_MIB as f64 / dd_s;
                b.seq_write_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;

                let c0 = read_proc_cpu_ticks(vc.pid());
                let r = vc.rpc(&format!(
                    "RUN_CMD BLKR_OK|dd if=/dev/vdb of=/dev/null bs=1M count={BLK_SEQ_MIB} iflag=direct 2>&1; echo BLKR'_'OK"
                ));
                let c1 = read_proc_cpu_ticks(vc.pid());
                let dd_s: f64 = r.split_whitespace().nth(1).unwrap().parse().unwrap();
                b.seq_read_mib_s = BLK_SEQ_MIB as f64 / dd_s;
                b.seq_read_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;

                let c0 = read_proc_cpu_ticks(vc.pid());
                let r = vc.rpc(&format!(
                    "RUN_CMD LATW_OK|dd if=/dev/zero of=/dev/vdb bs=4096 count={BLK_LAT_OPS} oflag=direct 2>&1; echo LATW'_'OK"
                ));
                let c1 = read_proc_cpu_ticks(vc.pid());
                let dd_s: f64 = r.split_whitespace().nth(1).unwrap().parse().unwrap();
                b.lat_write_4k_us = (dd_s * 1e6) / BLK_LAT_OPS as f64;
                b.lat_write_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;

                let c0 = read_proc_cpu_ticks(vc.pid());
                let r = vc.rpc(&format!(
                    "RUN_CMD LATR_OK|dd if=/dev/vdb of=/dev/null bs=4096 count={BLK_LAT_OPS} iflag=direct 2>&1; echo LATR'_'OK"
                ));
                let c1 = read_proc_cpu_ticks(vc.pid());
                let dd_s: f64 = r.split_whitespace().nth(1).unwrap().parse().unwrap();
                b.lat_read_4k_us = (dd_s * 1e6) / BLK_LAT_OPS as f64;
                b.lat_read_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;
                b
            };

            // Pause + Snapshot
            let pause_ms: f64 = vc.rpc("PAUSE").parse().unwrap();
            let snap_reply = vc.rpc(&format!(
                "SNAPSHOT {}|{}",
                state_path.display(),
                ram_path.display()
            ));
            let sp: Vec<&str> = snap_reply.split_whitespace().collect();
            let snap_ms: f64 = sp[0].parse().unwrap();
            let state_bytes: u64 = sp[1].parse().unwrap();
            let ram_logical_bytes: u64 = sp[2].parse().unwrap();
            let ram_alloc_bytes: u64 = sp[3].parse().unwrap();
            vc.stop();

            // Preserve clean rootfs at snapshot point
            fs::copy(&rootfs, &rootfs_snap).expect("copy rootfs snapshot");

            // Warm restore (ensure warm + sample residency)
            fs::copy(&rootfs_snap, &rootfs).expect("restore rootfs for warm");
            warm_page_cache(&ram_path);
            warm_page_cache(&state_path);
            let warm_res_pct = resident_pct(&ram_path);
            let warm = run_vivid_restore(
                cfg.ram_mib,
                &dir.path().join("vivid-warm.sock"),
                &state_path,
                &ram_path,
                &rootfs,
                &scratch,
                warm_res_pct,
                "WARM",
            );

            // Cold restore (evict page cache + sample residency)
            fs::copy(&rootfs_snap, &rootfs).expect("restore rootfs for cold");
            evict_page_cache(&ram_path);
            evict_page_cache(&state_path);
            evict_page_cache(&rootfs);
            evict_page_cache(&scratch);
            let cold_res_pct = resident_pct(&ram_path);
            let cold = run_vivid_restore(
                cfg.ram_mib,
                &dir.path().join("vivid-cold.sock"),
                &state_path,
                &ram_path,
                &rootfs,
                &scratch,
                cold_res_pct,
                "COLD",
            );

            FullTrial {
                boot_to_ready_ms,
                boot_to_exec_ms,
                exec_us,
                idle_mem,
                active_mem,
                blk,
                pause_ms,
                snap_ms,
                state_bytes,
                ram_logical_bytes,
                ram_alloc_bytes,
                warm,
                cold,
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn run_vivid_restore(
            ram_mib: u64,
            sock: &Path,
            state_path: &Path,
            ram_path: &Path,
            rootfs: &Path,
            scratch: &Path,
            mem_res_pct: f64,
            tag: &str,
        ) -> RestoreMetrics {
            let t0 = Instant::now();
            let mut vc = VividClient::spawn(sock, ram_mib);
            let restore_call_ms: f64 = vc
                .rpc(&format!(
                    "RESTORE_SHELL {}|{}|{}|{}",
                    state_path.display(),
                    ram_path.display(),
                    rootfs.display(),
                    scratch.display()
                ))
                .parse()
                .unwrap();
            let marker = format!("RES_{tag}_OK");
            let _ = vc.rpc(&format!(
                "RUN_CMD {marker}|/bin/true && echo RES'_'{}'_'OK",
                tag
            ));
            let restore_to_work_ms = t0.elapsed().as_secs_f64() * 1e3;
            let mem = read_proc_mem(vc.pid());
            let io = read_proc_io(vc.pid());
            vc.stop();
            RestoreMetrics {
                restore_call_ms,
                restore_to_work_ms,
                post_pss_kib: mem.pss_kib,
                post_rss_kib: mem.rss_kib,
                io_rchar: io.rchar,
                io_read_bytes: io.read_bytes,
                mem_res_pct,
            }
        }

        fn run_vivid_agent_trial(cfg: &Config, trial: usize) -> AgentTrial {
            let dir = TempDir::new(&cfg.workdir, &format!("vivid-agent-t{trial}"));
            let vmlinux = cfg.fixture.join("vmlinux");
            let rootfs = dir.path().join("rootfs.ext4");
            fs::copy(cfg.fixture.join("rootfs.ext4"), &rootfs).expect("copy rootfs");
            let sock = dir.path().join("vivid-agent.sock");

            let t0 = Instant::now();
            let mut vc = VividClient::spawn(&sock, cfg.ram_mib);
            let reply = vc.rpc(&format!(
                "BOOT_AGENT {}|{}",
                vmlinux.display(),
                rootfs.display()
            ));
            let boot_to_exec_ms = t0.elapsed().as_secs_f64() * 1e3;
            let nums: Vec<f64> = reply
                .split_whitespace()
                .map(|s| s.parse::<f64>().unwrap())
                .collect();
            let boot_to_hello_ms = boot_to_exec_ms - (nums[1] - nums[0]);

            let mut exec_us = Vec::with_capacity(cfg.exec_iters);
            for _ in 0..cfg.exec_iters {
                let us: f64 = vc.rpc("AGENT_EXEC").parse().unwrap();
                exec_us.push(us);
            }

            thread::sleep(Duration::from_millis(100));
            let idle_mem = read_proc_mem(vc.pid());
            vc.stop();

            AgentTrial {
                boot_to_hello_ms,
                boot_to_exec_ms,
                exec_us,
                idle_mem,
            }
        }

        fn run_firecracker_trial(
            cfg: &Config,
            fc_bin: &Path,
            trial: usize,
            clk_tck: f64,
        ) -> FullTrial {
            let dir = TempDir::new(&cfg.workdir, &format!("fc-t{trial}"));
            let vmlinux = cfg.fixture.join("vmlinux");
            let rootfs = dir.path().join("rootfs.ext4");
            let rootfs_snap = dir.path().join("rootfs.snap.ext4");
            let scratch = dir.path().join("scratch.raw");
            let state_path = dir.path().join("vmstate");
            let ram_path = dir.path().join("mem");
            fs::copy(cfg.fixture.join("rootfs.ext4"), &rootfs).expect("copy rootfs");
            prepare_scratch(&scratch);

            let sock = dir.path().join("fc.sock");
            let t0 = Instant::now();
            let mut vm = FcVm::spawn(fc_bin, &sock);
            vm.api(
                "PUT",
                "/machine-config",
                &format!(r#"{{"vcpu_count":1,"mem_size_mib":{}}}"#, cfg.ram_mib),
            );
            vm.api(
                "PUT",
                "/boot-source",
                &format!(
                    r#"{{"kernel_image_path":"{}","boot_args":"console=ttyS0 reboot=k panic=1 pci=off quiet root=/dev/vda rw init=/sbin/vivid-init"}}"#,
                    vmlinux.display()
                ),
            );
            vm.api(
                "PUT",
                "/drives/rootfs",
                &format!(
                    r#"{{"drive_id":"rootfs","path_on_host":"{}","is_root_device":true,"is_read_only":false}}"#,
                    rootfs.display()
                ),
            );
            vm.api(
                "PUT",
                "/drives/scratch",
                &format!(
                    r#"{{"drive_id":"scratch","path_on_host":"{}","is_root_device":false,"is_read_only":false}}"#,
                    scratch.display()
                ),
            );
            vm.api("PUT", "/actions", r#"{"action_type":"InstanceStart"}"#);
            let _ = vm.wait_marker(b"VIVID-FIXTURE-READY", t0 + BOOT_TIMEOUT);
            let boot_to_ready_ms = t0.elapsed().as_secs_f64() * 1e3;
            let _ = vm.run_cmd(
                "stty -echo; /bin/true && echo FIRST'_'OK",
                "FIRST_OK",
                Instant::now() + CMD_TIMEOUT,
            );
            let boot_to_exec_ms = t0.elapsed().as_secs_f64() * 1e3;

            // Exec latency
            let mut exec_us = Vec::with_capacity(cfg.exec_iters);
            for i in 0..cfg.exec_iters {
                let marker = format!("EXEC_{i}_OK");
                let (us, _) = vm.run_cmd(
                    &format!("/bin/true && echo EXEC'_'{}'_'OK", i),
                    &marker,
                    Instant::now() + CMD_TIMEOUT,
                );
                exec_us.push(us);
            }

            // Idle RAM
            thread::sleep(Duration::from_millis(100));
            let idle_mem = read_proc_mem(vm.pid());

            // Active RAM
            let _ = vm.run_cmd(
                &format!(
                    "dd if=/dev/urandom of=/tmp/active.bin bs=1M count={ACTIVE_TOUCH_MIB} status=none && echo ACT'_'OK"
                ),
                "ACT_OK",
                Instant::now() + CMD_TIMEOUT,
            );
            let active_mem = read_proc_mem(vm.pid());

            // Virtio-blk benchmarks on /dev/vdb
            let blk = {
                let mut b = BlkMetrics::default();
                let c0 = read_proc_cpu_ticks(vm.pid());
                let (_, seg) = vm.run_cmd(
                    &format!(
                        "dd if=/dev/zero of=/dev/vdb bs=1M count={BLK_SEQ_MIB} oflag=direct conv=fsync 2>&1; echo BLKW'_'OK"
                    ),
                    "BLKW_OK",
                    Instant::now() + CMD_TIMEOUT,
                );
                let c1 = read_proc_cpu_ticks(vm.pid());
                let dd_s = parse_dd_seconds(&seg).expect("parse fc seq write dd");
                b.seq_write_mib_s = BLK_SEQ_MIB as f64 / dd_s;
                b.seq_write_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;

                let c0 = read_proc_cpu_ticks(vm.pid());
                let (_, seg) = vm.run_cmd(
                    &format!(
                        "dd if=/dev/vdb of=/dev/null bs=1M count={BLK_SEQ_MIB} iflag=direct 2>&1; echo BLKR'_'OK"
                    ),
                    "BLKR_OK",
                    Instant::now() + CMD_TIMEOUT,
                );
                let c1 = read_proc_cpu_ticks(vm.pid());
                let dd_s = parse_dd_seconds(&seg).expect("parse fc seq read dd");
                b.seq_read_mib_s = BLK_SEQ_MIB as f64 / dd_s;
                b.seq_read_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;

                let c0 = read_proc_cpu_ticks(vm.pid());
                let (_, seg) = vm.run_cmd(
                    &format!(
                        "dd if=/dev/zero of=/dev/vdb bs=4096 count={BLK_LAT_OPS} oflag=direct 2>&1; echo LATW'_'OK"
                    ),
                    "LATW_OK",
                    Instant::now() + CMD_TIMEOUT,
                );
                let c1 = read_proc_cpu_ticks(vm.pid());
                let dd_s = parse_dd_seconds(&seg).expect("parse fc 4k write dd");
                b.lat_write_4k_us = (dd_s * 1e6) / BLK_LAT_OPS as f64;
                b.lat_write_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;

                let c0 = read_proc_cpu_ticks(vm.pid());
                let (_, seg) = vm.run_cmd(
                    &format!(
                        "dd if=/dev/vdb of=/dev/null bs=4096 count={BLK_LAT_OPS} iflag=direct 2>&1; echo LATR'_'OK"
                    ),
                    "LATR_OK",
                    Instant::now() + CMD_TIMEOUT,
                );
                let c1 = read_proc_cpu_ticks(vm.pid());
                let dd_s = parse_dd_seconds(&seg).expect("parse fc 4k read dd");
                b.lat_read_4k_us = (dd_s * 1e6) / BLK_LAT_OPS as f64;
                b.lat_read_cpu_ms = (c1.saturating_sub(c0) as f64) * 1000.0 / clk_tck;
                b
            };

            // Pause + Snapshot
            let tp = Instant::now();
            vm.api("PATCH", "/vm", r#"{"state":"Paused"}"#);
            let pause_ms = tp.elapsed().as_secs_f64() * 1e3;

            let ts = Instant::now();
            vm.api(
                "PUT",
                "/snapshot/create",
                &format!(
                    r#"{{"snapshot_type":"Full","snapshot_path":"{}","mem_file_path":"{}"}}"#,
                    state_path.display(),
                    ram_path.display()
                ),
            );
            let snap_ms = ts.elapsed().as_secs_f64() * 1e3;
            let state_bytes = fs::metadata(&state_path).expect("stat fc vmstate").len();
            let ram_meta = fs::metadata(&ram_path).expect("stat fc mem");
            let ram_logical_bytes = ram_meta.len();
            let ram_alloc_bytes = ram_meta.blocks() * 512;
            vm.stop();

            fs::copy(&rootfs, &rootfs_snap).expect("copy fc rootfs snap");

            // Warm restore
            fs::copy(&rootfs_snap, &rootfs).expect("restore fc rootfs for warm");
            warm_page_cache(&ram_path);
            warm_page_cache(&state_path);
            let warm_res_pct = resident_pct(&ram_path);
            let warm = run_fc_restore(
                fc_bin,
                &dir.path().join("fc-warm.sock"),
                &state_path,
                &ram_path,
                warm_res_pct,
                "WARM",
            );

            // Cold restore
            fs::copy(&rootfs_snap, &rootfs).expect("restore fc rootfs for cold");
            evict_page_cache(&ram_path);
            evict_page_cache(&state_path);
            evict_page_cache(&rootfs);
            evict_page_cache(&scratch);
            let cold_res_pct = resident_pct(&ram_path);
            let cold = run_fc_restore(
                fc_bin,
                &dir.path().join("fc-cold.sock"),
                &state_path,
                &ram_path,
                cold_res_pct,
                "COLD",
            );

            FullTrial {
                boot_to_ready_ms,
                boot_to_exec_ms,
                exec_us,
                idle_mem,
                active_mem,
                blk,
                pause_ms,
                snap_ms,
                state_bytes,
                ram_logical_bytes,
                ram_alloc_bytes,
                warm,
                cold,
            }
        }

        fn run_fc_restore(
            fc_bin: &Path,
            sock: &Path,
            state_path: &Path,
            ram_path: &Path,
            mem_res_pct: f64,
            tag: &str,
        ) -> RestoreMetrics {
            let t0 = Instant::now();
            let mut vm = FcVm::spawn(fc_bin, sock);
            let tl = Instant::now();
            vm.api(
                "PUT",
                "/snapshot/load",
                &format!(
                    r#"{{"snapshot_path":"{}","mem_backend":{{"backend_path":"{}","backend_type":"File"}},"resume_vm":true}}"#,
                    state_path.display(),
                    ram_path.display()
                ),
            );
            let restore_call_ms = tl.elapsed().as_secs_f64() * 1e3;
            let marker = format!("RES_{tag}_OK");
            let _ = vm.run_cmd(
                &format!("/bin/true && echo RES'_'{}'_'OK", tag),
                &marker,
                Instant::now() + CMD_TIMEOUT,
            );
            let restore_to_work_ms = t0.elapsed().as_secs_f64() * 1e3;
            let mem = read_proc_mem(vm.pid());
            let io = read_proc_io(vm.pid());
            vm.stop();
            RestoreMetrics {
                restore_call_ms,
                restore_to_work_ms,
                post_pss_kib: mem.pss_kib,
                post_rss_kib: mem.rss_kib,
                io_rchar: io.rchar,
                io_read_bytes: io.read_bytes,
                mem_res_pct,
            }
        }

        fn fmt_f64_row(label: &str, v: &[f64], f: &[f64], unit: &str) {
            let (vm, (vlo, vhi)) = (median_f64(v), min_max_f64(v));
            let (fm, (flo, fhi)) = (median_f64(f), min_max_f64(f));
            println!(
                "{label:<32} vivid={vm:>9.2} [{vlo:.2}..{vhi:.2}] {unit:<6} | firecracker={fm:>9.2} [{flo:.2}..{fhi:.2}] {unit}"
            );
        }

        fn fmt_u64_row(label: &str, v: &[u64], f: &[u64], unit: &str) {
            let (vm, (vlo, vhi)) = (median_u64(v), min_max_u64(v));
            let (fm, (flo, fhi)) = (median_u64(f), min_max_u64(f));
            println!(
                "{label:<32} vivid={vm:>9} [{vlo}..{vhi}] {unit:<6} | firecracker={fm:>9} [{flo}..{fhi}] {unit}"
            );
        }

        pub(super) fn run(args: &[String]) {
            let cfg = parse_config(args);
            match Kvm::open() {
                Ok(_) => {}
                Err(PlatformError::Unsupported) => {
                    println!("firecracker_compare: skipped (/dev/kvm unavailable)");
                    return;
                }
                Err(err) => panic!("Kvm::open failed: {err}"),
            }
            let Some(fc_bin) = cfg.firecracker.as_ref() else {
                println!(
                    "firecracker_compare: skipped (pass --firecracker <path> or set RVISOR_FIRECRACKER_BIN)"
                );
                return;
            };
            if !fc_bin.is_file() {
                panic!("firecracker binary not found at {}", fc_bin.display());
            }
            if !cfg.fixture.join("vmlinux").is_file() || !cfg.fixture.join("rootfs.ext4").is_file()
            {
                println!(
                    "firecracker_compare: skipped (fixture missing vmlinux/rootfs.ext4 in {})",
                    cfg.fixture.display()
                );
                return;
            }

            let fc_ver = firecracker_version(fc_bin);
            let clk_tck = detect_clk_tck();
            let fs_type = detect_fs_type(&cfg.workdir);
            let loadavg = fs::read_to_string("/proc/loadavg")
                .unwrap_or_default()
                .trim()
                .to_owned();
            let has_agent = fs::read_to_string(cfg.fixture.join("MANIFEST"))
                .map(|m| m.lines().any(|l| l.starts_with("vivid_agent_sha256=")))
                .unwrap_or(false);

            println!(
                "firecracker_compare: firecracker={fc_ver:?} trials={} exec_iters={} ram_mib={} vcpus=1 scratch_mib={} workdir_fs={fs_type} clk_tck={clk_tck:.0} loadavg_start=\"{loadavg}\"",
                cfg.trials, cfg.exec_iters, cfg.ram_mib, SCRATCH_DISK_MIB
            );

            let mut vivid_trials = Vec::with_capacity(cfg.trials);
            let mut fc_trials = Vec::with_capacity(cfg.trials);
            let mut agent_trials = Vec::with_capacity(cfg.trials);

            for t in 0..cfg.trials {
                let (vt, ft) = if t.is_multiple_of(2) {
                    let v = run_vivid_shell_trial(&cfg, t, clk_tck);
                    let f = run_firecracker_trial(&cfg, fc_bin, t, clk_tck);
                    (v, f)
                } else {
                    let f = run_firecracker_trial(&cfg, fc_bin, t, clk_tck);
                    let v = run_vivid_shell_trial(&cfg, t, clk_tck);
                    (v, f)
                };
                println!(
                    "trial={t} arm=vivid       boot_exec={:.2}ms exec_p50={:.0}us idle_pss={}KiB active_pss={}KiB seq_w={:.1}MiB/s seq_r={:.1}MiB/s lat4k_w={:.1}us lat4k_r={:.1}us pause={:.2}ms snap={:.2}ms warm_res={:.2}ms(res={:.0}%) cold_res={:.2}ms(res={:.0}%,read={}KiB)",
                    vt.boot_to_exec_ms,
                    median_f64(&vt.exec_us),
                    vt.idle_mem.pss_kib,
                    vt.active_mem.pss_kib,
                    vt.blk.seq_write_mib_s,
                    vt.blk.seq_read_mib_s,
                    vt.blk.lat_write_4k_us,
                    vt.blk.lat_read_4k_us,
                    vt.pause_ms,
                    vt.snap_ms,
                    vt.warm.restore_to_work_ms,
                    vt.warm.mem_res_pct,
                    vt.cold.restore_to_work_ms,
                    vt.cold.mem_res_pct,
                    vt.cold.io_read_bytes / 1024,
                );
                println!(
                    "trial={t} arm=firecracker boot_exec={:.2}ms exec_p50={:.0}us idle_pss={}KiB active_pss={}KiB seq_w={:.1}MiB/s seq_r={:.1}MiB/s lat4k_w={:.1}us lat4k_r={:.1}us pause={:.2}ms snap={:.2}ms warm_res={:.2}ms(res={:.0}%) cold_res={:.2}ms(res={:.0}%,read={}KiB)",
                    ft.boot_to_exec_ms,
                    median_f64(&ft.exec_us),
                    ft.idle_mem.pss_kib,
                    ft.active_mem.pss_kib,
                    ft.blk.seq_write_mib_s,
                    ft.blk.seq_read_mib_s,
                    ft.blk.lat_write_4k_us,
                    ft.blk.lat_read_4k_us,
                    ft.pause_ms,
                    ft.snap_ms,
                    ft.warm.restore_to_work_ms,
                    ft.warm.mem_res_pct,
                    ft.cold.restore_to_work_ms,
                    ft.cold.mem_res_pct,
                    ft.cold.io_read_bytes / 1024,
                );
                vivid_trials.push(vt);
                fc_trials.push(ft);

                if has_agent {
                    let at = run_vivid_agent_trial(&cfg, t);
                    println!(
                        "trial={t} arm=vivid_agent boot_exec={:.2}ms boot_hello={:.2}ms exec_p50={:.0}us exec_p99={:.0}us idle_pss={}KiB",
                        at.boot_to_exec_ms,
                        at.boot_to_hello_ms,
                        median_f64(&at.exec_us),
                        percentile_f64(&at.exec_us, 0.99),
                        at.idle_mem.pss_kib,
                    );
                    agent_trials.push(at);
                }
            }

            let loadavg_end = fs::read_to_string("/proc/loadavg")
                .unwrap_or_default()
                .trim()
                .to_owned();

            println!(
                "\n=== SUMMARY (median [min..max] across {} interleaved trials, loadavg_end=\"{loadavg_end}\") ===",
                cfg.trials
            );
            let v_collect =
                |f: fn(&FullTrial) -> f64| vivid_trials.iter().map(f).collect::<Vec<_>>();
            let f_collect = |f: fn(&FullTrial) -> f64| fc_trials.iter().map(f).collect::<Vec<_>>();
            let vu_collect =
                |f: fn(&FullTrial) -> u64| vivid_trials.iter().map(f).collect::<Vec<_>>();
            let fu_collect = |f: fn(&FullTrial) -> u64| fc_trials.iter().map(f).collect::<Vec<_>>();

            fmt_f64_row(
                "boot_to_ready",
                &v_collect(|t| t.boot_to_ready_ms),
                &f_collect(|t| t.boot_to_ready_ms),
                "ms",
            );
            fmt_f64_row(
                "boot_to_first_exec",
                &v_collect(|t| t.boot_to_exec_ms),
                &f_collect(|t| t.boot_to_exec_ms),
                "ms",
            );

            let v_exec_all: Vec<f64> = vivid_trials
                .iter()
                .flat_map(|t| t.exec_us.iter().copied())
                .collect();
            let f_exec_all: Vec<f64> = fc_trials
                .iter()
                .flat_map(|t| t.exec_us.iter().copied())
                .collect();
            println!(
                "{:<32} vivid={:>9.1} p95={:.1} p99={:.1} us     | firecracker={:>9.1} p95={:.1} p99={:.1} us",
                "exec_latency_pooled",
                median_f64(&v_exec_all),
                percentile_f64(&v_exec_all, 0.95),
                percentile_f64(&v_exec_all, 0.99),
                median_f64(&f_exec_all),
                percentile_f64(&f_exec_all, 0.95),
                percentile_f64(&f_exec_all, 0.99),
            );
            fmt_f64_row(
                "exec_latency_trial_p50",
                &vivid_trials
                    .iter()
                    .map(|t| median_f64(&t.exec_us))
                    .collect::<Vec<_>>(),
                &fc_trials
                    .iter()
                    .map(|t| median_f64(&t.exec_us))
                    .collect::<Vec<_>>(),
                "us",
            );

            fmt_u64_row(
                "idle_pss",
                &vu_collect(|t| t.idle_mem.pss_kib),
                &fu_collect(|t| t.idle_mem.pss_kib),
                "KiB",
            );
            fmt_u64_row(
                "idle_pss_anon",
                &vu_collect(|t| t.idle_mem.pss_anon_kib),
                &fu_collect(|t| t.idle_mem.pss_anon_kib),
                "KiB",
            );
            fmt_u64_row(
                "idle_pss_file",
                &vu_collect(|t| t.idle_mem.pss_file_kib),
                &fu_collect(|t| t.idle_mem.pss_file_kib),
                "KiB",
            );
            fmt_u64_row(
                "idle_pss_shmem",
                &vu_collect(|t| t.idle_mem.pss_shmem_kib),
                &fu_collect(|t| t.idle_mem.pss_shmem_kib),
                "KiB",
            );
            fmt_u64_row(
                "idle_rss",
                &vu_collect(|t| t.idle_mem.rss_kib),
                &fu_collect(|t| t.idle_mem.rss_kib),
                "KiB",
            );
            fmt_u64_row(
                "active_pss_32m",
                &vu_collect(|t| t.active_mem.pss_kib),
                &fu_collect(|t| t.active_mem.pss_kib),
                "KiB",
            );
            fmt_u64_row(
                "active_pss_anon_32m",
                &vu_collect(|t| t.active_mem.pss_anon_kib),
                &fu_collect(|t| t.active_mem.pss_anon_kib),
                "KiB",
            );
            fmt_u64_row(
                "active_pss_shmem_32m",
                &vu_collect(|t| t.active_mem.pss_shmem_kib),
                &fu_collect(|t| t.active_mem.pss_shmem_kib),
                "KiB",
            );
            fmt_u64_row(
                "active_rss_32m",
                &vu_collect(|t| t.active_mem.rss_kib),
                &fu_collect(|t| t.active_mem.rss_kib),
                "KiB",
            );
            fmt_u64_row(
                "active_vm_hwm",
                &vu_collect(|t| t.active_mem.vm_hwm_kib),
                &fu_collect(|t| t.active_mem.vm_hwm_kib),
                "KiB",
            );

            fmt_f64_row(
                "blk_seq_write_64m",
                &v_collect(|t| t.blk.seq_write_mib_s),
                &f_collect(|t| t.blk.seq_write_mib_s),
                "MiB/s",
            );
            fmt_f64_row(
                "blk_seq_write_cpu",
                &v_collect(|t| t.blk.seq_write_cpu_ms),
                &f_collect(|t| t.blk.seq_write_cpu_ms),
                "ms",
            );
            fmt_f64_row(
                "blk_seq_read_64m",
                &v_collect(|t| t.blk.seq_read_mib_s),
                &f_collect(|t| t.blk.seq_read_mib_s),
                "MiB/s",
            );
            fmt_f64_row(
                "blk_seq_read_cpu",
                &v_collect(|t| t.blk.seq_read_cpu_ms),
                &f_collect(|t| t.blk.seq_read_cpu_ms),
                "ms",
            );
            fmt_f64_row(
                "blk_4k_write_lat",
                &v_collect(|t| t.blk.lat_write_4k_us),
                &f_collect(|t| t.blk.lat_write_4k_us),
                "us/op",
            );
            fmt_f64_row(
                "blk_4k_write_cpu",
                &v_collect(|t| t.blk.lat_write_cpu_ms),
                &f_collect(|t| t.blk.lat_write_cpu_ms),
                "ms",
            );
            fmt_f64_row(
                "blk_4k_read_lat",
                &v_collect(|t| t.blk.lat_read_4k_us),
                &f_collect(|t| t.blk.lat_read_4k_us),
                "us/op",
            );
            fmt_f64_row(
                "blk_4k_read_cpu",
                &v_collect(|t| t.blk.lat_read_cpu_ms),
                &f_collect(|t| t.blk.lat_read_cpu_ms),
                "ms",
            );

            fmt_f64_row(
                "pause_duration",
                &v_collect(|t| t.pause_ms),
                &f_collect(|t| t.pause_ms),
                "ms",
            );
            fmt_f64_row(
                "snapshot_create",
                &v_collect(|t| t.snap_ms),
                &f_collect(|t| t.snap_ms),
                "ms",
            );
            fmt_u64_row(
                "snapshot_state_bytes",
                &vu_collect(|t| t.state_bytes),
                &fu_collect(|t| t.state_bytes),
                "B",
            );
            fmt_u64_row(
                "snapshot_ram_logical",
                &vu_collect(|t| t.ram_logical_bytes),
                &fu_collect(|t| t.ram_logical_bytes),
                "B",
            );
            fmt_u64_row(
                "snapshot_ram_alloc",
                &vu_collect(|t| t.ram_alloc_bytes),
                &fu_collect(|t| t.ram_alloc_bytes),
                "B",
            );

            fmt_f64_row(
                "warm_restore_call",
                &v_collect(|t| t.warm.restore_call_ms),
                &f_collect(|t| t.warm.restore_call_ms),
                "ms",
            );
            fmt_f64_row(
                "warm_restore_to_work",
                &v_collect(|t| t.warm.restore_to_work_ms),
                &f_collect(|t| t.warm.restore_to_work_ms),
                "ms",
            );
            fmt_u64_row(
                "warm_restore_post_pss",
                &vu_collect(|t| t.warm.post_pss_kib),
                &fu_collect(|t| t.warm.post_pss_kib),
                "KiB",
            );
            fmt_u64_row(
                "warm_restore_post_rss",
                &vu_collect(|t| t.warm.post_rss_kib),
                &fu_collect(|t| t.warm.post_rss_kib),
                "KiB",
            );
            fmt_u64_row(
                "warm_restore_rchar",
                &vu_collect(|t| t.warm.io_rchar),
                &fu_collect(|t| t.warm.io_rchar),
                "B",
            );
            fmt_u64_row(
                "warm_restore_read_bytes",
                &vu_collect(|t| t.warm.io_read_bytes),
                &fu_collect(|t| t.warm.io_read_bytes),
                "B",
            );
            fmt_f64_row(
                "warm_pre_residency",
                &v_collect(|t| t.warm.mem_res_pct),
                &f_collect(|t| t.warm.mem_res_pct),
                "%",
            );

            fmt_f64_row(
                "cold_restore_call",
                &v_collect(|t| t.cold.restore_call_ms),
                &f_collect(|t| t.cold.restore_call_ms),
                "ms",
            );
            fmt_f64_row(
                "cold_restore_to_work",
                &v_collect(|t| t.cold.restore_to_work_ms),
                &f_collect(|t| t.cold.restore_to_work_ms),
                "ms",
            );
            fmt_u64_row(
                "cold_restore_post_pss",
                &vu_collect(|t| t.cold.post_pss_kib),
                &fu_collect(|t| t.cold.post_pss_kib),
                "KiB",
            );
            fmt_u64_row(
                "cold_restore_post_rss",
                &vu_collect(|t| t.cold.post_rss_kib),
                &fu_collect(|t| t.cold.post_rss_kib),
                "KiB",
            );
            fmt_u64_row(
                "cold_restore_rchar",
                &vu_collect(|t| t.cold.io_rchar),
                &fu_collect(|t| t.cold.io_rchar),
                "B",
            );
            fmt_u64_row(
                "cold_restore_read_bytes",
                &vu_collect(|t| t.cold.io_read_bytes),
                &fu_collect(|t| t.cold.io_read_bytes),
                "B",
            );
            fmt_f64_row(
                "cold_pre_residency",
                &v_collect(|t| t.cold.mem_res_pct),
                &f_collect(|t| t.cold.mem_res_pct),
                "%",
            );

            if !agent_trials.is_empty() {
                let ab: Vec<f64> = agent_trials.iter().map(|t| t.boot_to_exec_ms).collect();
                let ah: Vec<f64> = agent_trials.iter().map(|t| t.boot_to_hello_ms).collect();
                let ae: Vec<f64> = agent_trials
                    .iter()
                    .flat_map(|t| t.exec_us.iter().copied())
                    .collect();
                let ap: Vec<u64> = agent_trials.iter().map(|t| t.idle_mem.pss_kib).collect();
                let ar: Vec<u64> = agent_trials.iter().map(|t| t.idle_mem.rss_kib).collect();
                let (abm, (ablo, abhi)) = (median_f64(&ab), min_max_f64(&ab));
                let (ahm, (ahlo, ahhi)) = (median_f64(&ah), min_max_f64(&ah));
                let (apm, (aplo, aphi)) = (median_u64(&ap), min_max_u64(&ap));
                let (arm, (arlo, arhi)) = (median_u64(&ar), min_max_u64(&ar));
                println!(
                    "\n=== VIVID NATIVE AGENT CHANNEL (init=/sbin/rvisor-vivid-agent on hvc1) ==="
                );
                println!(
                    "agent_boot_to_hello              vivid_agent={ahm:>9.2} [{ahlo:.2}..{ahhi:.2}] ms"
                );
                println!(
                    "agent_boot_to_first_exec         vivid_agent={abm:>9.2} [{ablo:.2}..{abhi:.2}] ms"
                );
                println!(
                    "agent_exec_latency_pooled        vivid_agent={:>9.1} p95={:.1} p99={:.1} us",
                    median_f64(&ae),
                    percentile_f64(&ae, 0.95),
                    percentile_f64(&ae, 0.99),
                );
                println!(
                    "agent_idle_pss                   vivid_agent={apm:>9} [{aplo}..{aphi}] KiB"
                );
                println!(
                    "agent_idle_rss                   vivid_agent={arm:>9} [{arlo}..{arhi}] KiB"
                );
            }
        }
    }
}
