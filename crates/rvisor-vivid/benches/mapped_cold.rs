//! Benchmark: how much a Linux guest gets done while one of its tasks waits for cold data, by
//! where the data is and how the task reaches it. One vCPU unless asked.
//!
//! A background shell loop counts, and notes its own longest pause, while a foreground command
//! waits. The foreground command is a plain sleep (the control), a read of a cold block of a
//! virtio-blk disk, a read of a cold page of a persistent-memory disk through the block layer
//! or of a file on a `dax` mount through `read` (the guest kernel copies the page), or a
//! program run from the `dax` mount whose own pages are cold (the program touches them itself).
//! The host holds each cold piece back for a fixed delay.
//!
//! Run in an optimised build with:
//! `cargo bench -p rvisor-vivid --bench mapped_cold`

#![forbid(unsafe_code)]

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
fn main() {
    println!("mapped_cold: requires x86-64 or arm64 Linux");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
fn main() {
    bench::run();
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::collections::BTreeSet;
    use std::fs::{self, File, OpenOptions};
    use std::io;
    use std::os::unix::fs::FileExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::Kvm;
    #[cfg(target_arch = "aarch64")]
    use rvisor_vivid::arm64::{
        Arm64Machine as Machine, ConsoleConfig, ExtraDevices, LazyMapped, MachineConfig, Mapped,
        MappedMemory,
    };
    use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
    use rvisor_vivid::console;
    use rvisor_vivid::pmem::PMEM_ALIGN;
    #[cfg(target_arch = "x86_64")]
    use rvisor_vivid::x86_64::{
        ConsoleConfig, ExtraDevices, LazyMapped, MachineConfig, Mapped, MappedMemory,
        X86_64Machine as Machine,
    };

    /// The fixture's directory under `target/fixtures` and the kernel file in it.
    #[cfg(target_arch = "x86_64")]
    const FIXTURE: (&str, &str) = ("target/fixtures/x86_64-vivid", "vmlinux");
    #[cfg(target_arch = "aarch64")]
    const FIXTURE: (&str, &str) = ("target/fixtures/arm64-vivid", "Image");

    const TRIALS_ENV: &str = "RVISOR_VIVID_TRIALS";
    const VCPUS_ENV: &str = "RVISOR_VIVID_VCPUS";
    const DEFAULT_TRIALS: usize = 12;
    const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
    const DEADLINE: Duration = Duration::from_secs(120);
    const PAGE: u64 = 4096;
    /// One delay for each of these the guest first reads, on the disk and the raw pmem device.
    const UNIT: u64 = 2 * 1024 * 1024;
    /// Below this the guest's own probing of a device at boot is served at once.
    const COLD_FROM: u64 = 8 * 1024 * 1024;
    const COLD_DEVICE_BYTES: u64 = 64 * 1024 * 1024;
    const DELAY: Duration = Duration::from_millis(500);
    /// For each cold page of the program run from the `dax` mount.
    const EXEC_PAGE_DELAY: Duration = Duration::from_millis(50);
    /// Where in the image's copy of the shell the `read` trials start, in pages: past what a
    /// program's start touches.
    const DAX_READ_FROM_PAGE: u64 = 160;
    /// Programs the script has not run before, so their own pages in the image are cold.
    const EXEC_APPLETS: [&str; 18] = [
        "ps",
        "df",
        "free",
        "id",
        "uname -a",
        "ip addr",
        "ifconfig",
        "stat /",
        "date",
        "ls /",
        "wc /proc/version",
        "sed -n 1p /proc/version",
        "head -n 1 /proc/version",
        "tail -n 1 /proc/version",
        "hostname",
        "env",
        "mktemp -u",
        "uptime",
    ];

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-mapped-cold-{}-{id}",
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

    struct StopOnDrop(Machine);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = self.0.stop();
        }
    }

    /// Sleeps once for each cold unit a caller first reaches, and keeps the order they came in.
    #[derive(Default)]
    struct ColdUnits {
        seen: Mutex<BTreeSet<u64>>,
        order: Mutex<Vec<u64>>,
    }

    impl ColdUnits {
        fn wait_if_first(&self, offset: u64) {
            if offset >= COLD_FROM && self.seen.lock().expect("seen").insert(offset / UNIT) {
                self.order.lock().expect("order").push(offset / UNIT);
                thread::sleep(DELAY);
            }
        }

        fn order(&self) -> Vec<u64> {
            self.order.lock().expect("order").clone()
        }
    }

    struct DelayDisk {
        inner: FileBlockBackend,
        cold: Arc<ColdUnits>,
    }

    impl BlockBackend for DelayDisk {
        fn len(&self) -> u64 {
            self.inner.len()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.cold.wait_if_first(offset);
            self.inner.read_at(offset, buf)
        }

        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.inner.write_at(offset, buf)
        }

        fn flush(&self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    struct Trial {
        arm: String,
        wait_s: f64,
        count: f64,
        longest_pause_ms: f64,
        async_ready: u64,
    }

    fn trials() -> usize {
        match std::env::var(TRIALS_ENV) {
            Ok(raw) => raw
                .parse()
                .ok()
                .filter(|n| (1..=EXEC_APPLETS.len()).contains(n))
                .unwrap_or_else(|| panic!("{TRIALS_ENV} is 1 to {}", EXEC_APPLETS.len())),
            Err(_) => DEFAULT_TRIALS,
        }
    }

    fn vcpus() -> u8 {
        match std::env::var(VCPUS_ENV) {
            Ok(raw) => raw
                .parse()
                .ok()
                .filter(|n| (1..=4).contains(n))
                .unwrap_or_else(|| panic!("{VCPUS_ENV} is 1 to 4")),
            Err(_) => 1,
        }
    }

    fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
        let dir = std::env::var_os("RVISOR_VIVID_FIXTURE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(FIXTURE.0));
        let (kernel, rootfs) = (dir.join(FIXTURE.1), dir.join("rootfs.ext4"));
        (kernel.is_file() && rootfs.is_file()).then_some((kernel, rootfs))
    }

    fn open(path: &Path, writable: bool) -> File {
        OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .expect("open file")
    }

    fn disk(backend: impl BlockBackend + 'static, read_only: bool) -> Block<Box<dyn BlockBackend>> {
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, read_only, 256).expect("Block::new")
    }

    fn type_line(machine: &Machine, line: &str) {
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

    fn wait_for(machine: &Machine, needle: &str) {
        if !machine.wait_console(needle.as_bytes(), Instant::now() + DEADLINE) {
            let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            panic!("the guest did not print {needle}\n--- hvc0 ---\n{text}");
        }
    }

    fn field(line: &str, name: &str) -> Option<f64> {
        line.split_whitespace()
            .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
            .and_then(|value| value.parse().ok())
    }

    fn parse_trials(text: &str) -> Vec<Trial> {
        text.lines()
            .filter_map(|line| {
                let line = line.trim();
                let arm = line.strip_prefix("TRIAL arm=")?.split_whitespace().next()?;
                Some(Trial {
                    arm: arm.to_owned(),
                    wait_s: field(line, "t1")? - field(line, "t0")?,
                    count: field(line, "b")?,
                    longest_pause_ms: field(line, "p")? * 10.0,
                    async_ready: (field(line, "h1")? - field(line, "h0")?) as u64,
                })
            })
            .collect()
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

    pub fn run() {
        let (trials, vcpus) = (trials(), vcpus());
        match Kvm::open() {
            Ok(_) => {}
            Err(PlatformError::Unsupported) => {
                println!("mapped_cold: no usable /dev/kvm");
                return;
            }
            Err(err) => panic!("Kvm::open: {err:?}"),
        }
        let Some((kernel_path, rootfs_path)) = locate_fixture() else {
            println!("mapped_cold: no guest fixture (set RVISOR_VIVID_FIXTURE)");
            return;
        };

        let tmp = TempDir::new();
        let root_path = tmp.0.join("rootfs.ext4");
        let image_path = tmp.0.join("image.ext4");
        let disk_path = tmp.0.join("disk.img");
        fs::copy(&rootfs_path, &root_path).expect("copy the root image");
        fs::copy(&rootfs_path, &image_path).expect("copy the mapped image");
        let image_len = fs::metadata(&image_path)
            .expect("image")
            .len()
            .next_multiple_of(PMEM_ALIGN);
        open(&image_path, true)
            .set_len(image_len)
            .expect("pad the image");
        File::create_new(&disk_path)
            .and_then(|f| f.set_len(COLD_DEVICE_BYTES))
            .expect("create the disk");

        // pmem0: the image, a page at a time; once armed, each page that is asked for is held
        // back.
        let armed = Arc::new(AtomicBool::new(false));
        let held_pages = Arc::new(AtomicUsize::new(0));
        let image = open(&image_path, false);
        let resolve_image = {
            let (armed, held_pages) = (Arc::clone(&armed), Arc::clone(&held_pages));
            move |memory: &MappedMemory, offset: u64, len: u64| {
                if armed.load(Ordering::Acquire) {
                    held_pages.fetch_add(1, Ordering::AcqRel);
                    thread::sleep(EXEC_PAGE_DELAY);
                }
                let mut page = vec![0u8; len as usize];
                image
                    .read_exact_at(&mut page, offset)
                    .map_err(|_| PlatformError::InvalidArgument)?;
                memory.fill(offset, &page)
            }
        };
        // pmem1: zeroes, one delay for each cold unit.
        let (disk_cold, pmem_cold) = (Arc::<ColdUnits>::default(), Arc::<ColdUnits>::default());
        let resolve_cold = {
            let cold = Arc::clone(&pmem_cold);
            move |memory: &MappedMemory, offset: u64, len: u64| {
                cold.wait_if_first(offset);
                let page = vec![0u8; len as usize];
                memory.fill(offset, &page)
            }
        };

        let mut kernel = File::open(&kernel_path).expect("open the kernel");
        let machine = match Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 1024 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(disk(
                    FileBlockBackend::new(open(&root_path, true)).expect("root backend"),
                    false,
                )),
                output_capacity: 0,
                agent_channel: None,
                extra: ExtraDevices {
                    disks: vec![disk(
                        DelayDisk {
                            inner: FileBlockBackend::new(open(&disk_path, false))
                                .expect("disk backend"),
                            cold: Arc::clone(&disk_cold),
                        },
                        true,
                    )],
                    mapped: vec![
                        Mapped::Lazy(LazyMapped {
                            len: image_len,
                            missing: None,
                            prepare: None,
                            resolve: Box::new(resolve_image),
                        }),
                        Mapped::Lazy(LazyMapped {
                            len: COLD_DEVICE_BYTES,
                            missing: None,
                            prepare: None,
                            resolve: Box::new(resolve_cold),
                        }),
                    ],
                    ..Default::default()
                },
            },
            &mut kernel,
        ) {
            Ok(machine) => StopOnDrop(machine),
            Err(rvisor_vivid::Error::Platform(PlatformError::Unsupported)) => {
                println!("mapped_cold: no kernel-mode userfaultfd on this host");
                return;
            }
            Err(err) => panic!("Machine::start: {err:?}"),
        };
        let m = &machine.0;

        wait_for(m, "VIVID-FIXTURE-READY");
        // The quotes keep each marker out of the shell's echo of what is typed.
        type_line(
            m,
            "mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; /tmp/pm/bin/busybox true; \
             echo WARM\"\"-DONE=$?",
        );
        wait_for(m, "WARM-DONE=0");
        armed.store(true, Ordering::Release);

        type_line(
            m,
            "hyp() { h=0; while read n c rest; do [ \"$n\" = HYP: ] && h=$c; done < /proc/interrupts; \
             echo $h; }",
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
             h0=$(hyp); t0=$(up); \"$@\" >/dev/null 2>&1; t1=$(up); h1=$(hyp); \
             touch /tmp/stop; wait; \
             echo \"TRIAL arm=$arm t0=$t0 t1=$t1 $(cat /tmp/b) h0=$h0 h1=$h1\"; }",
        );
        for (k, applet) in EXEC_APPLETS.iter().take(trials).enumerate() {
            let skip = (COLD_FROM + k as u64 * UNIT) / PAGE;
            type_line(m, "T sleep sleep 0.5");
            type_line(
                m,
                &format!("T blk dd if=/dev/vdb of=/dev/null bs=4096 skip={skip} count=1"),
            );
            type_line(
                m,
                &format!("T pmem-read dd if=/dev/pmem1 of=/dev/null bs=4096 skip={skip} count=1"),
            );
            type_line(m, &format!("T pmem-exec /tmp/pm/bin/busybox {applet}"));
            // Four pages of a file on the `dax` mount, through `read`: the kernel copies them.
            type_line(
                m,
                &format!(
                    "T dax-read dd if=/tmp/pm/bin/busybox of=/dev/null bs=4096 skip={} count=4",
                    DAX_READ_FROM_PAGE + 4 * k as u64
                ),
            );
        }
        type_line(m, "echo BENCH\"\"-DONE");
        wait_for(m, "BENCH-DONE");

        let text = String::from_utf8_lossy(&m.console_output().snapshot()).into_owned();
        let all = parse_trials(&text);
        println!(
            "mapped_cold: trials={trials} vcpus={vcpus} ram_mib={} delay_ms={} \
             exec_page_delay_ms={} (override with {TRIALS_ENV}=<n>, {VCPUS_ENV}=<n>)",
            GUEST_RAM_BYTES >> 20,
            DELAY.as_millis(),
            EXEC_PAGE_DELAY.as_millis()
        );
        let mut control: Vec<f64> = all
            .iter()
            .filter(|t| t.arm == "sleep" && t.wait_s > 0.0)
            .map(|t| t.count / t.wait_s)
            .collect();
        assert_eq!(control.len(), trials, "control trials\n{text}");
        let control_rate = median(&mut control);
        println!("control: the loop counts {control_rate:.0} a second beside a sleeping task");
        for arm in ["sleep", "blk", "pmem-read", "pmem-exec", "dax-read"] {
            let of_arm: Vec<&Trial> = all.iter().filter(|t| t.arm == arm).collect();
            // A program that found none of its pages cold waited for nothing.
            let waited: Vec<&&Trial> = of_arm.iter().filter(|t| t.wait_s >= 0.04).collect();
            if waited.is_empty() {
                println!("arm={arm:<9} | ran={} waited=0", of_arm.len());
                continue;
            }
            let mut wait_ms: Vec<f64> = waited.iter().map(|t| t.wait_s * 1000.0).collect();
            let mut share: Vec<f64> = waited
                .iter()
                .map(|t| t.count / t.wait_s / control_rate)
                .collect();
            let mut ready: Vec<f64> = waited.iter().map(|t| t.async_ready as f64).collect();
            let mut pause: Vec<f64> = waited.iter().map(|t| t.longest_pause_ms).collect();
            let (wait_med, share_med, ready_med, pause_med) = (
                median(&mut wait_ms),
                median(&mut share),
                median(&mut ready),
                median(&mut pause),
            );
            println!(
                "arm={arm:<9} | ran={} waited={} | wait_ms: median={wait_med:.0} min={:.0} \
                 max={:.0} | loop_longest_pause_ms: median={pause_med:.0} min={:.0} max={:.0} | \
                 loop_share_of_control: median={share_med:.2} min={:.2} max={:.2} | \
                 async_page_ready: median={ready_med:.0} min={:.0} max={:.0}",
                of_arm.len(),
                waited.len(),
                wait_ms[0],
                wait_ms[wait_ms.len() - 1],
                pause[0],
                pause[pause.len() - 1],
                share[0],
                share[share.len() - 1],
                ready[0],
                ready[ready.len() - 1],
            );
        }
        println!(
            "pmem0 pages held back after the warm-up: {}",
            held_pages.load(Ordering::Acquire)
        );
        println!(
            "cold units in the order reached: disk={:?} pmem1={:?}",
            disk_cold.order(),
            pmem_cold.order()
        );
    }
}
