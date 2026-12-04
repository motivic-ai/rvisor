//! Benchmark: a Linux guest whose root filesystem is fetched as it is first read, by how much
//! one fetch brings, on mapped memory and on a virtio-blk disk. The image holds either an ext4
//! root or the EROFS lower of an overlayfs root with a private writable ext4 upper. One vCPU.
//!
//! Every fetch is held back for the same delay, and with `RVISOR_VIVID_ORIGIN_MBIT` set, for
//! its bytes at that rate as well. A fetch brings the aligned window around what was asked
//! for: one page (nothing supplied ahead), 64 KiB, 256 KiB, 2 MiB, or 8 MiB. On mapped memory the
//! image is mounted with DAX and a fetch is a call to the device's resolver. On virtio-blk a
//! fetch is a read that reaches a window for the first time. Each root also runs with nothing
//! held back. The overlay boots from a local read-only disk, mounts its lower, upper and
//! overlay, then pivots and runs the fixture's init. Two more arms on the mapped ext4 root
//! fetch ahead of the guest in windows of 2 MiB and 8 MiB. Each learns its own window order
//! in a run before the trials. From the moment the machine is built, one host thread fetches
//! windows in that order and maps them through `PreparedMachine::mapped_memory`. The order of
//! the arms rotates by one each trial.
//!
//! Each run boots, runs a first command, and then four pieces of work beside a shell loop that
//! notes its own longest pause: programs it has not run, a walk of a directory tree, the small
//! files of every eighth directory read, and one 2 MiB file read.
//!
//! Run in an optimised build with:
//! `cargo bench -p rvisor-vivid --bench mapped_ahead`
//!
//! `RVISOR_VIVID_ROOTS` selects a comma-separated list of blk, mapped, overlay-blk and
//! overlay-mapped (default: all four). `RVISOR_VIVID_OVERLAY_OPTS` adds overlayfs mount options.
//! The mapped roots need virtio-pmem and the overlay roots need EROFS and overlayfs in the
//! fixture's kernel, as `cargo xtask fixtures --vivid --arch x86_64` builds it.

#![forbid(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn main() {
    println!("mapped_ahead: requires x86-64 Linux");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn main() {
    bench::run();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod bench {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::collections::BTreeMap;
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::fd::AsFd as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_blob::LocalDirStore;
    use rvisor_image::{build_root_lower, build_root_upper, ingest_rootfs_tar};
    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::Kvm;
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::console;
    use rvisor_vivid::pmem::PMEM_ALIGN;
    use rvisor_vivid::x86_64::{
        ConsoleConfig, ExtraDevices, LazyMapped, MachineConfig, Mapped, MappedMemory, X86_64Machine,
    };

    const TRIALS_ENV: &str = "RVISOR_VIVID_TRIALS";
    const DELAY_ENV: &str = "RVISOR_VIVID_ORIGIN_DELAY_MS";
    const RATE_ENV: &str = "RVISOR_VIVID_ORIGIN_MBIT";
    const ROOTS_ENV: &str = "RVISOR_VIVID_ROOTS";
    const OPTS_ENV: &str = "RVISOR_VIVID_OVERLAY_OPTS";
    const DEFAULT_ROOTS: &str = "blk,mapped,overlay-blk,overlay-mapped";
    const DEFAULT_TRIALS: usize = 3;
    const DEFAULT_DELAY_MS: u64 = 20;
    const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
    const DEADLINE: Duration = Duration::from_secs(900);
    const PAGE: u64 = 4096;
    /// What one fetch brings, by arm; `None` holds nothing back.
    const WINDOWS: [(&str, Option<u64>); 6] = [
        ("4K", Some(PAGE)),
        ("64K", Some(64 * 1024)),
        ("256K", Some(256 * 1024)),
        ("2M", Some(2 * 1024 * 1024)),
        ("8M", Some(8 * 1024 * 1024)),
        ("all", None),
    ];
    const PHASES: [&str; 4] = ["exec", "meta", "files", "read"];
    const CORPUS_DIRS: u64 = 160;
    /// `seq 1 40000` is 228,894 bytes: 55 files of 4,096 bytes and one of 3,614.
    const CORPUS_FILES_A_DIR: u64 = 56;
    /// The small files read are those of every eighth directory.
    const FILES_EVERY: u64 = 8;
    const MAPPED_ROOT: &str = "root=/dev/pmem0 rootflags=dax rw rootwait init=/sbin/vivid-init";

    #[derive(Clone, Copy, PartialEq)]
    enum Root {
        Blk,
        Mapped,
        OverlayBlk,
        OverlayMapped,
    }

    impl Root {
        fn name(self) -> &'static str {
            match self {
                Self::Blk => "blk",
                Self::Mapped => "mapped",
                Self::OverlayBlk => "overlay-blk",
                Self::OverlayMapped => "overlay-mapped",
            }
        }

        fn mapped(self) -> bool {
            matches!(self, Self::Mapped | Self::OverlayMapped)
        }

        fn overlay(self) -> bool {
            matches!(self, Self::OverlayBlk | Self::OverlayMapped)
        }
    }

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-mapped-ahead-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct StopOnDrop(X86_64Machine);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = self.0.stop();
        }
    }

    /// What a fetch costs: `delay`, and its bytes at `mbit` megabits a second unless that is 0.
    #[derive(Clone, Copy)]
    struct Cost {
        delay: Duration,
        mbit: u64,
    }

    impl Cost {
        fn of(self, bytes: u64) -> Duration {
            let transfer = (bytes * 8000).checked_div(self.mbit).unwrap_or(0);
            self.delay + Duration::from_nanos(transfer)
        }
    }

    /// Where the image comes from: each window is fetched once, and a fetch takes its `cost`.
    struct Origin {
        window: u64,
        /// The image's length: its last window may be shorter than the others.
        len: u64,
        cost: Cost,
        /// When each window asked for is there, and the windows in the order asked for.
        asked: Mutex<(BTreeMap<u64, Instant>, Vec<u64>)>,
        requests: AtomicU64,
        bytes: AtomicU64,
    }

    impl Origin {
        fn new(window: u64, len: u64, cost: Cost) -> Arc<Self> {
            Arc::new(Self {
                window,
                len,
                cost,
                asked: Mutex::default(),
                requests: AtomicU64::new(0),
                bytes: AtomicU64::new(0),
            })
        }

        /// One fetch for the windows of `[offset, offset + len)` that nobody asked for before,
        /// and a wait for those another thread's fetch is still bringing.
        fn fetch(&self, offset: u64, len: u64) {
            let (first, last) = (offset / self.window, (offset + len - 1) / self.window);
            let there = {
                let mut asked = self.asked.lock().expect("asked");
                let (ready, order) = &mut *asked;
                let new: Vec<u64> = (first..=last)
                    .filter(|unit| !ready.contains_key(unit))
                    .collect();
                if !new.is_empty() {
                    let bytes: u64 = new.iter().map(|unit| self.holds(*unit)).sum();
                    self.requests.fetch_add(1, Ordering::AcqRel);
                    self.bytes.fetch_add(bytes, Ordering::AcqRel);
                    let at = Instant::now() + self.cost.of(bytes);
                    ready.extend(new.iter().map(|unit| (*unit, at)));
                    order.extend(new);
                }
                (first..=last)
                    .filter_map(|unit| ready.get(&unit))
                    .max()
                    .copied()
            };
            let wait = there.map_or(Duration::ZERO, |at| {
                at.saturating_duration_since(Instant::now())
            });
            if !wait.is_zero() {
                thread::sleep(wait);
            }
        }

        /// The windows in the order they were first asked for.
        fn order(&self) -> Vec<u64> {
            self.asked.lock().expect("asked").1.clone()
        }

        /// The bytes of the image in one window: fewer in a last window the image's end cuts.
        fn holds(&self, unit: u64) -> u64 {
            self.window.min(self.len.saturating_sub(unit * self.window))
        }

        fn counts(&self) -> (u64, u64) {
            (
                self.requests.load(Ordering::Acquire),
                self.bytes.load(Ordering::Acquire),
            )
        }
    }

    struct OriginDisk {
        inner: FileBlockBackend,
        origin: Arc<Origin>,
    }

    impl BlockBackend for OriginDisk {
        fn len(&self) -> u64 {
            self.inner.len()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.origin.fetch(offset, buf.len() as u64);
            self.inner.read_at(offset, buf)
        }

        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.inner.write_at(offset, buf)
        }

        fn flush(&self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    #[derive(Clone, Copy, Default)]
    struct Phase {
        wait_ms: f64,
        pause_ms: f64,
        async_ready: f64,
        requests: f64,
        kib: f64,
    }

    #[derive(Default)]
    struct Run {
        ready_ms: f64,
        overlay_setup_ms: Option<f64>,
        first_ms: f64,
        requests_ready: f64,
        kib_ready: f64,
        async_ready_boot: f64,
        private_kib_ready: Option<f64>,
        private_runs_ready: Option<f64>,
        private_kib_end: Option<f64>,
        private_runs_end: Option<f64>,
        /// Everything the origin was asked for from the build of the machine to the last piece
        /// of work, which is more than the counts by Ready and of the pieces of work add up to.
        requests_end: f64,
        kib_end: f64,
        phases: [Phase; PHASES.len()],
        /// The origin's windows in the order the run asked for them.
        order: Vec<u64>,
    }

    fn env_number(name: &str, default: u64, max: u64) -> u64 {
        match std::env::var(name) {
            Ok(raw) => raw
                .parse()
                .ok()
                .filter(|n| (1..=max).contains(n))
                .unwrap_or_else(|| panic!("{name} is 1 to {max}")),
            Err(_) => default,
        }
    }

    fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
        let dir = std::env::var_os("RVISOR_VIVID_FIXTURE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target/fixtures/x86_64-vivid"));
        let (vmlinux, rootfs) = (dir.join("vmlinux"), dir.join("rootfs.ext4"));
        (vmlinux.is_file() && rootfs.is_file()).then_some((vmlinux, rootfs))
    }

    fn open(path: &Path, writable: bool) -> File {
        OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .expect("open file")
    }

    fn disk(
        path: &Path,
        read_only: bool,
        origin: Option<&Arc<Origin>>,
    ) -> Block<Box<dyn BlockBackend>> {
        let inner = FileBlockBackend::new(open(path, !read_only)).expect("disk backend");
        let backend: Box<dyn BlockBackend> = match origin {
            None => Box::new(inner),
            Some(origin) => Box::new(OriginDisk {
                inner,
                origin: Arc::clone(origin),
            }),
        };
        Block::new(backend, read_only, 256).expect("Block::new")
    }

    fn config(
        root_disk: Option<Block<Box<dyn BlockBackend>>>,
        extra: ExtraDevices,
        extra_cmdline: &str,
    ) -> MachineConfig {
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from(extra_cmdline),
            console: ConsoleConfig {
                output_capacity: 1024 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk,
            output_capacity: 0,
            agent_channel: None,
            extra,
        }
    }

    fn type_line(machine: &X86_64Machine, line: &str) {
        let deadline = Instant::now() + DEADLINE;
        let bytes = format!("{line}\n");
        let mut sent = 0usize;
        while sent < bytes.len() {
            let n = machine.write_console_input(&bytes.as_bytes()[sent..]);
            sent += n;
            if n == 0 {
                assert!(Instant::now() < deadline, "console input not taken");
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn console_text(machine: &X86_64Machine) -> String {
        String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned()
    }

    fn wait_for(machine: &X86_64Machine, needle: &str) {
        if !machine.wait_console(needle.as_bytes(), Instant::now() + DEADLINE) {
            panic!(
                "the guest did not print {needle}\n--- hvc0 ---\n{}",
                console_text(machine)
            );
        }
    }

    /// The line of the console that starts with `prefix`, once it has been printed whole.
    fn wait_line(machine: &X86_64Machine, prefix: &str) -> String {
        wait_for(machine, prefix);
        let deadline = Instant::now() + DEADLINE;
        loop {
            let text = console_text(machine);
            let from = text.find(prefix).expect("the prefix was printed");
            if let Some(len) = text[from..].find('\n') {
                return text[from..from + len].trim().to_owned();
            }
            assert!(Instant::now() < deadline, "line {prefix} never ended");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn field(line: &str, name: &str) -> f64 {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in {line}"))
    }

    /// Counts maximal contiguous runs and total bytes handed over by ascending `save_mapped` calls.
    #[derive(Default)]
    struct SavedRuns {
        bytes: u64,
        runs: u64,
        prev_end: Option<u64>,
    }

    impl SavedRuns {
        fn record(&mut self, offset: u64, len: u64) {
            if len == 0 {
                return;
            }
            assert!(
                self.prev_end.is_none_or(|end| offset >= end),
                "save_mapped calls must be ascending and non-overlapping: offset={offset}, prev_end={:?}",
                self.prev_end
            );
            if self.prev_end != Some(offset) {
                self.runs += 1;
            }
            self.prev_end = Some(offset + len);
            self.bytes += len;
        }
    }

    fn median(values: &mut [f64]) -> f64 {
        values.sort_by(f64::total_cmp);
        let mid = values.len() / 2;
        if values.len().is_multiple_of(2) {
            (values[mid - 1] + values[mid]) / 2.0
        } else {
            values[mid]
        }
    }

    /// `median (min..max)` of one number over the runs of an arm.
    fn spread(runs: &[Run], of: impl Fn(&Run) -> f64) -> String {
        let mut values: Vec<f64> = runs.iter().map(of).collect();
        let med = median(&mut values);
        format!(
            "{med:.0} ({:.0}..{:.0})",
            values[0],
            values[values.len() - 1]
        )
    }

    const OVERLAY_INIT: &str = r#"#!/bin/sh
set -e
export PATH=/sbin:/bin
trap 'echo "VIVID-OVERLAY-FAILED $step"; while :; do sleep 60; done' EXIT

step=proc
[ -e /proc/mounts ] || mount -t proc proc /proc
step=dev
grep -q ' /dev ' /proc/mounts || mount -t devtmpfs devtmpfs /dev
step=cmdline
read -r cmdline < /proc/cmdline
for word in $cmdline; do
    case "$word" in
        rvisor.lower=*) lower=${word#*=} ;;
        rvisor.upper=*) upper=${word#*=} ;;
        rvisor.lower_opts=*) lower_opts=${word#*=} ;;
        rvisor.overlay_opts=*) overlay_opts=${word#*=} ;;
    esac
done
uptime_cs() {
    read -r u rest < /proc/uptime
    echo $((${u%.*} * 100 + 1${u#*.} - 100))
}
start=$(uptime_cs)
step=lower
mount -t erofs -o "ro${lower_opts:+,$lower_opts}" "$lower" /lower
step=upper
mount -t ext4 "$upper" /upper
step=overlay
mount -t overlay -o "lowerdir=/lower,upperdir=/upper/upper,workdir=/upper/work${overlay_opts:+,$overlay_opts}" overlay /newroot
end=$(uptime_cs)
echo "VIVID-OVERLAY setup_cs=$((end-start))"
step=pivot
cd /newroot
/bin/busybox pivot_root . mnt
step=detach
umount -l /mnt
step=init
exec /sbin/vivid-init
"#;

    /// Fills the fixture's root with the corpus and exports the underlying tree for EROFS.
    fn add_corpus(vmlinux: &Path, image: &Path, tar: Option<&Path>) -> String {
        let mut extra = ExtraDevices::default();
        if let Some(tar) = tar {
            File::create(tar)
                .expect("create tar disk")
                .set_len(2 * fs::metadata(image).expect("image").len())
                .expect("size tar disk");
            extra.disks.push(disk(tar, false, None));
        }
        let mut kernel = File::open(vmlinux).expect("open vmlinux");
        let machine = StopOnDrop(
            X86_64Machine::start(
                config(
                    Some(disk(image, false, None)),
                    extra,
                    "init=/sbin/vivid-init",
                ),
                &mut kernel,
            )
            .expect("X86_64Machine::start (corpus)"),
        );
        let m = &machine.0;
        wait_for(m, "VIVID-FIXTURE-READY");
        type_line(
            m,
            &format!(
                "mkdir /corpus; d=0; \
                 while [ $d -lt {CORPUS_DIRS} ]; do mkdir /corpus/d$d || break; \
                 (set -o pipefail && /bin/busybox seq 1 40000 | \
                 /bin/busybox split -b 4096 -a 3 - /corpus/d$d/f) || break; d=$((d+1)); done; \
                 dd if=/dev/zero of=/corpus/big bs=65536 count=32 2>/dev/null && \
                 mkdir -p /lower /upper /newroot /mnt; rc=$?; \
                 k=$(df -k / | tail -1 | while read fs blocks used rest; do echo $used; done); \
                 echo \"COR\"\"PUS dirs=$d image_used_kib=$k rc=$rc\""
            ),
        );
        let line = wait_line(m, "CORPUS dirs=");
        assert!(
            field(&line, "dirs") == CORPUS_DIRS as f64 && field(&line, "rc") == 0.0,
            "{line}"
        );
        type_line(
            m,
            &format!("cat > /sbin/vivid-overlay-init <<'EOF'\n{OVERLAY_INIT}EOF"),
        );
        let export = if tar.is_some() {
            " && mount -t ext4 -o ro /dev/vda /mnt && /bin/busybox tar -cf /dev/vdb -C /mnt . && sync"
        } else {
            ""
        };
        // No directory of the corpus is read before this: read while the image is writable, a
        // directory has its access time set, and the measured ext4 guest no longer sets it on
        // its walk. The count is of visible names: the 160 directories and `big`, 56 in each.
        type_line(
            m,
            &format!(
                "chmod 0755 /sbin/vivid-overlay-init && sync && mount -o remount,ro /{export}; rc=$?; \
                 set -- /corpus/*; top=$#; t=0; odd=0; \
                 for x in /corpus/d*; do set -- $x/*; t=$((t+$#)); \
                 [ $# -eq {CORPUS_FILES_A_DIR} ] || odd=$((odd+1)); done; \
                 echo EX\"\"PORTED sealed=$rc top=$top files=$t odd_dirs=$odd"
            ),
        );
        let exported = wait_line(m, "EXPORTED sealed=");
        assert!(
            field(&exported, "sealed") == 0.0
                && field(&exported, "top") == (CORPUS_DIRS + 1) as f64
                && field(&exported, "files") == (CORPUS_DIRS * CORPUS_FILES_A_DIR) as f64
                && field(&exported, "odd_dirs") == 0.0,
            "{line} {exported}"
        );
        format!("{line} {}", exported.trim_start_matches("EXPORTED "))
    }

    struct Images {
        ext4: PathBuf,
        lower: PathBuf,
        upper: PathBuf,
        scratch: PathBuf,
    }

    /// One boot of one arm, from a cold start to the end of the four pieces of work. With
    /// `ahead`, a host thread also fetches those windows in that order and maps each.
    fn run_one(
        vmlinux: &Path,
        images: &Images,
        root: Root,
        window: Option<u64>,
        ahead: Option<&[u64]>,
        cost: Cost,
        overlay_opts: &str,
    ) -> Option<Run> {
        let image = if root.overlay() {
            &images.lower
        } else {
            &images.ext4
        };
        let image_len = fs::metadata(image).expect("image").len();
        let origin = window.map(|window| Origin::new(window, image_len, cost));
        let mut extra = ExtraDevices::default();
        if root.mapped() {
            extra.mapped.push(match &origin {
                None => Mapped::from(open(image, false)),
                Some(origin) => {
                    let (origin, file) = (Arc::clone(origin), open(image, false));
                    Mapped::Lazy(LazyMapped {
                        len: image_len,
                        missing: None,
                        prepare: None,
                        resolve: Box::new(move |memory: &MappedMemory, offset: u64, _: u64| {
                            let unit = offset / origin.window;
                            origin.fetch(offset, PAGE);
                            let at = unit * origin.window;
                            memory.map_piece(at, file.as_fd(), at, origin.holds(unit))
                        }),
                    })
                }
            });
        }
        let (root_disk, mut cmdline) = match root {
            Root::Mapped => (None, String::from(MAPPED_ROOT)),
            Root::Blk => {
                fs::copy(image, &images.scratch).expect("copy the image");
                (
                    Some(disk(&images.scratch, false, origin.as_ref())),
                    String::from("init=/sbin/vivid-init"),
                )
            }
            Root::OverlayBlk | Root::OverlayMapped => {
                let devices = if root.mapped() {
                    "rvisor.lower=/dev/pmem0 rvisor.lower_opts=dax=always rvisor.upper=/dev/vdb"
                } else {
                    extra.disks.push(disk(image, true, origin.as_ref()));
                    "rvisor.lower=/dev/vdb rvisor.upper=/dev/vdc"
                };
                fs::copy(&images.upper, &images.scratch).expect("copy the upper");
                extra.disks.push(disk(&images.scratch, false, None));
                (
                    Some(disk(&images.ext4, true, None)),
                    format!("init=/sbin/vivid-overlay-init {devices}"),
                )
            }
        };
        if root.overlay() && !overlay_opts.is_empty() {
            cmdline.push_str(&format!(" rvisor.overlay_opts={overlay_opts}"));
        }
        let counts = || origin.as_ref().map_or((0, 0), |origin| origin.counts());

        let mut kernel = File::open(vmlinux).expect("open vmlinux");
        let t0 = Instant::now();
        let prepared = match X86_64Machine::build(config(root_disk, extra, &cmdline), &mut kernel) {
            Ok(prepared) => prepared,
            Err(rvisor_vivid::Error::Platform(PlatformError::Unsupported)) => return None,
            Err(err) => panic!("X86_64Machine::build: {err:?}"),
        };
        let supplier = ahead.zip(origin.as_ref()).map(|(order, origin)| {
            let memory = prepared.mapped_memory(0).expect("the root's memory");
            let (origin, file, order) = (Arc::clone(origin), open(image, false), order.to_vec());
            thread::spawn(move || {
                for unit in order {
                    let at = unit * origin.window;
                    origin.fetch(at, PAGE);
                    // Refused once the machine is gone.
                    if memory
                        .map_piece(at, file.as_fd(), at, origin.holds(unit))
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        let mut machine = StopOnDrop(prepared.start().expect("PreparedMachine::start"));
        let mut run = Run::default();
        if root.overlay() {
            let deadline = Instant::now() + DEADLINE;
            while !machine.0.wait_console(
                b"VIVID-FIXTURE-READY",
                Instant::now() + Duration::from_millis(20),
            ) {
                let text = console_text(&machine.0);
                if text.contains("VIVID-OVERLAY-FAILED ") {
                    panic!("{}", wait_line(&machine.0, "VIVID-OVERLAY-FAILED "));
                }
                assert!(
                    Instant::now() < deadline,
                    "overlay root never ready\n{text}"
                );
            }
        } else {
            wait_for(&machine.0, "VIVID-FIXTURE-READY");
        }
        run.ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (requests, bytes) = counts();
        (run.requests_ready, run.kib_ready) = (requests as f64, bytes as f64 / 1024.0);
        // The quotes keep each marker out of the shell's echo of what is typed.
        type_line(&machine.0, "echo FIR\"\"ST-DONE");
        wait_for(&machine.0, "FIRST-DONE");
        run.first_ms = t0.elapsed().as_secs_f64() * 1000.0;

        if root.overlay() {
            run.overlay_setup_ms = Some(
                10.0 * field(
                    &wait_line(&machine.0, "VIVID-OVERLAY setup_cs="),
                    "setup_cs",
                ),
            );
        }

        let private_saved = |machine: &mut X86_64Machine| {
            let mut saved = SavedRuns::default();
            machine.pause().expect("pause");
            machine
                .save_mapped(0, &mut |offset, page| {
                    saved.record(offset, page.len() as u64);
                    Ok(())
                })
                .expect("save_mapped");
            machine.resume();
            (saved.bytes as f64 / 1024.0, saved.runs as f64)
        };
        if root.mapped() {
            let (kib, runs) = private_saved(&mut machine.0);
            run.private_kib_ready = Some(kib);
            run.private_runs_ready = Some(runs);
        }

        let m = &machine.0;
        type_line(
            m,
            "hyp() { while read n c rest; do [ \"$n\" = HYP: ] && echo $c; done < /proc/interrupts; }",
        );
        type_line(m, "up() { read u rest < /proc/uptime; echo $u; }");
        // The loop reads the clock each time round and keeps the longest step between two
        // readings, in hundredths of a second.
        type_line(
            m,
            "L() { i=0; p=0; l=0; while [ ! -e /tmp/stop ]; do i=$((i+1)); \
             read u rest < /proc/uptime; c=$((${u%.*}*100+1${u#*.}-100)); \
             [ $l -gt 0 ] && [ $((c-l)) -gt $p ] && p=$((c-l)); l=$c; done; \
             echo \"b=$i p=$p\" > /tmp/b; }",
        );
        type_line(
            m,
            "T() { arm=$1; shift; rm -f /tmp/stop; L & \
             h0=$(hyp); t0=$(up); \"$@\" >/dev/null 2>&1; rc=$?; t1=$(up); h1=$(hyp); \
             touch /tmp/stop; wait; \
             echo \"TRIAL arm=$arm rc=$rc t0=$t0 t1=$t1 $(cat /tmp/b) h0=$h0 h1=$h1\"; }",
        );
        type_line(m, "echo \"BO\"\"OT hyp=$(hyp)\"");
        run.async_ready_boot = field(&wait_line(m, "BOOT hyp="), "hyp");

        let work = [
            String::from(
                "T exec /bin/sh -e -c 'ps; df; free; id; uname -a; stat /; date; hostname; uptime; \
                 ip addr; ifconfig; wc /proc/version; sed -n 1p /proc/version; mktemp -u'",
            ),
            String::from("T meta ls -lR /corpus"),
            format!(
                "T files /bin/sh -e -c 'd=0; while [ $d -lt {CORPUS_DIRS} ]; do cat /corpus/d$d/*; \
                 d=$((d+{FILES_EVERY})); done'"
            ),
            String::from("T read dd if=/corpus/big of=/dev/null bs=65536"),
        ];
        for (index, line) in work.iter().enumerate() {
            let before = counts();
            type_line(m, line);
            let trial = wait_line(m, &format!("TRIAL arm={} ", PHASES[index]));
            let after = counts();
            assert_eq!(field(&trial, "rc"), 0.0, "the work failed: {trial}");
            run.phases[index] = Phase {
                wait_ms: (field(&trial, "t1") - field(&trial, "t0")) * 1000.0,
                pause_ms: field(&trial, "p") * 10.0,
                async_ready: field(&trial, "h1") - field(&trial, "h0"),
                requests: (after.0 - before.0) as f64,
                kib: (after.1 - before.1) as f64 / 1024.0,
            };
        }
        let (requests, bytes) = counts();
        (run.requests_end, run.kib_end) = (requests as f64, bytes as f64 / 1024.0);
        if root.mapped() {
            let (kib, runs) = private_saved(&mut machine.0);
            run.private_kib_end = Some(kib);
            run.private_runs_end = Some(runs);
        }
        drop(machine);
        if let Some(supplier) = supplier {
            supplier.join().expect("the supplying thread");
        }
        run.order = origin.as_ref().map_or(Vec::new(), |origin| origin.order());
        Some(run)
    }

    pub fn run() {
        let selection = std::env::var(ROOTS_ENV).unwrap_or_else(|_| DEFAULT_ROOTS.to_owned());
        let mut roots = Vec::new();
        for name in selection.split(',') {
            let root = [
                Root::Blk,
                Root::Mapped,
                Root::OverlayBlk,
                Root::OverlayMapped,
            ]
            .into_iter()
            .find(|r| r.name() == name)
            .unwrap_or_else(|| panic!("unknown root in {ROOTS_ENV}: {name:?}"));
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        let overlay_opts = std::env::var(OPTS_ENV).unwrap_or_default();
        assert!(
            !overlay_opts.contains(char::is_whitespace),
            "{OPTS_ENV} must be one command line word"
        );
        println!("{ROOTS_ENV}={selection} {OPTS_ENV}={overlay_opts}");
        let trials = env_number(TRIALS_ENV, DEFAULT_TRIALS as u64, 20) as usize;
        let cost = Cost {
            delay: Duration::from_millis(env_number(DELAY_ENV, DEFAULT_DELAY_MS, 1000)),
            mbit: env_number(RATE_ENV, 0, 1_000_000),
        };
        match Kvm::open() {
            Ok(_) => {}
            Err(PlatformError::Unsupported) => {
                println!("mapped_ahead: no usable /dev/kvm");
                return;
            }
            Err(err) => panic!("Kvm::open: {err:?}"),
        }
        let Some((vmlinux, rootfs)) = locate_fixture() else {
            println!("mapped_ahead: no guest fixture (set RVISOR_VIVID_FIXTURE)");
            return;
        };
        // Without the driver the mapped arms stop at boot, waiting for a root that never appears.
        let config = vmlinux.with_file_name("kernel.config");
        if roots.iter().any(|r| r.mapped())
            && fs::read_to_string(&config).is_ok_and(|c| !c.contains("CONFIG_VIRTIO_PMEM=y"))
        {
            println!(
                "mapped_ahead: the fixture's kernel has no CONFIG_VIRTIO_PMEM \
                 (rebuild it with `cargo xtask fixtures --vivid --arch x86_64`)"
            );
            return;
        }
        // A window that the image's end cuts short is charged for what it holds.
        let cut = Origin::new(
            8 << 20,
            66 << 20,
            Cost {
                delay: Duration::ZERO,
                mbit: 0,
            },
        );
        cut.fetch((66 << 20) - PAGE, PAGE);
        cut.fetch((66 << 20) - PAGE, PAGE);
        assert_eq!(cut.counts(), (1, 2 << 20), "the last window's bytes");
        // Adjacent save_mapped calls merge into one run; a gap starts another.
        let mut runs_check = SavedRuns::default();
        runs_check.record(0, PAGE);
        runs_check.record(PAGE, PAGE);
        runs_check.record(4 * PAGE, PAGE);
        assert_eq!((runs_check.runs, runs_check.bytes), (2, 3 * PAGE));

        let tmp = TempDir::new();
        let images = Images {
            ext4: tmp.0.join("image.ext4"),
            lower: tmp.0.join("lower.erofs"),
            upper: tmp.0.join("upper.ext4"),
            scratch: tmp.0.join("disk.ext4"),
        };
        let image_len = fs::copy(&rootfs, &images.ext4).expect("copy the image");
        assert!(
            image_len.is_multiple_of(PMEM_ALIGN),
            "image is {image_len} bytes"
        );
        let tar = roots
            .iter()
            .any(|r| r.overlay())
            .then(|| tmp.0.join("root.tar"));
        let corpus = add_corpus(&vmlinux, &images.ext4, tar.as_deref());
        if let Some(tar) = tar {
            let store = LocalDirStore::open(tmp.0.join("store")).expect("open image store");
            let ingested = ingest_rootfs_tar(
                &store,
                io::BufReader::new(open(&tar, false)),
                Default::default(),
                &Default::default(),
            )
            .expect("ingest root tar");
            let lower =
                build_root_lower(&store, &ingested.image_id, &images.lower).expect("build lower");
            build_root_upper(64 << 20, &images.upper).expect("build upper");
            println!("overlay: lower_mib={} upper_mib=64", lower.size_bytes >> 20);
        }

        println!(
            "mapped_ahead: trials={trials} origin_delay_ms={} origin_mbit={} ram_mib={} \
             image_mib={} vcpus=1 (override with {TRIALS_ENV}=<n>, {DELAY_ENV}=<n>, \
             {RATE_ENV}=<n>)",
            cost.delay.as_millis(),
            if cost.mbit == 0 {
                String::from("unlimited")
            } else {
                cost.mbit.to_string()
            },
            GUEST_RAM_BYTES >> 20,
            image_len >> 20
        );
        println!("image: the fixture's root file system and {corpus}");

        let unsupported = || println!("mapped_ahead: no kernel-mode userfaultfd on this host");
        let mut arms: Vec<_> = roots
            .iter()
            .copied()
            .flat_map(|root| WINDOWS.map(|(label, window)| (root, label, window, None)))
            .collect();
        if roots.contains(&Root::Mapped) {
            for (label, mib) in [("2Mahead", 2), ("8Mahead", 8)] {
                let window = Some(mib << 20);
                let Some(asked) = run_one(
                    &vmlinux,
                    &images,
                    Root::Mapped,
                    window,
                    None,
                    cost,
                    &overlay_opts,
                ) else {
                    return unsupported();
                };
                println!(
                    "{label}: supplies {} windows of {mib} MiB, in the order a run before the trials asked",
                    asked.order.len()
                );
                arms.push((Root::Mapped, label, window, Some(asked.order)));
            }
        }
        let mut runs: Vec<Vec<Run>> = arms.iter().map(|_| Vec::new()).collect();
        for trial in 0..trials {
            for step in 0..arms.len() {
                let index = (trial + step) % arms.len();
                let (root, label, window, ref order) = arms[index];
                let ahead = order.as_deref();
                let Some(run) =
                    run_one(&vmlinux, &images, root, window, ahead, cost, &overlay_opts)
                else {
                    return unsupported();
                };
                let root = root.name();
                println!(
                    "run root={root} fetch={label} trial={trial} ready_ms={:.0} first_ms={:.0} \
                     requests_ready={:.0} kib_ready={:.0} async_ready_boot={:.0} \
                     private_kib_ready={} private_runs_ready={} private_kib_end={} \
                     private_runs_end={} overlay_setup_ms={} requests_end={:.0} kib_end={:.0}",
                    run.ready_ms,
                    run.first_ms,
                    run.requests_ready,
                    run.kib_ready,
                    run.async_ready_boot,
                    run.private_kib_ready
                        .map_or(String::from("-"), |k| format!("{k:.0}")),
                    run.private_runs_ready
                        .map_or(String::from("-"), |n| format!("{n:.0}")),
                    run.private_kib_end
                        .map_or(String::from("-"), |k| format!("{k:.0}")),
                    run.private_runs_end
                        .map_or(String::from("-"), |n| format!("{n:.0}")),
                    run.overlay_setup_ms
                        .map_or(String::from("-"), |ms| format!("{ms:.0}")),
                    run.requests_end,
                    run.kib_end,
                );
                for (phase, name) in run.phases.iter().zip(PHASES) {
                    println!(
                        "run root={root} fetch={label} trial={trial} work={name} wait_ms={:.0} \
                         loop_longest_pause_ms={:.0} requests={:.0} kib={:.0} async_ready={:.0}",
                        phase.wait_ms, phase.pause_ms, phase.requests, phase.kib, phase.async_ready
                    );
                }
                runs[index].push(run);
            }
        }

        println!("summary: median (min..max) over {trials} runs");
        for (&(root, label, _, _), runs) in arms.iter().zip(&runs) {
            let root = root.name();
            let optional = |of: fn(&Run) -> Option<f64>| {
                if of(&runs[0]).is_some() {
                    spread(runs, |r| of(r).unwrap())
                } else {
                    String::from("-")
                }
            };
            println!(
                "root={root:<6} fetch={label:<7} | ready_ms={} | first_command_ms={} | \
                 requests_to_ready={} | kib_to_ready={} | async_ready_at_first_command={} | \
                 private_kib_at_ready={} | private_runs_at_ready={} | private_kib_at_end={} | \
                 private_runs_at_end={} | overlay_setup_ms={} | requests_at_end={} | kib_at_end={}",
                spread(runs, |r| r.ready_ms),
                spread(runs, |r| r.first_ms),
                spread(runs, |r| r.requests_ready),
                spread(runs, |r| r.kib_ready),
                spread(runs, |r| r.async_ready_boot),
                optional(|r| r.private_kib_ready),
                optional(|r| r.private_runs_ready),
                optional(|r| r.private_kib_end),
                optional(|r| r.private_runs_end),
                optional(|r| r.overlay_setup_ms),
                spread(runs, |r| r.requests_end),
                spread(runs, |r| r.kib_end),
            );
            for (index, name) in PHASES.iter().enumerate() {
                println!(
                    "root={root:<6} fetch={label:<7} work={name:<5} | wait_ms={} | \
                     loop_longest_pause_ms={} | requests={} | kib={} | async_ready={}",
                    spread(runs, |r| r.phases[index].wait_ms),
                    spread(runs, |r| r.phases[index].pause_ms),
                    spread(runs, |r| r.phases[index].requests),
                    spread(runs, |r| r.phases[index].kib),
                    spread(runs, |r| r.phases[index].async_ready),
                );
            }
        }
    }
}
