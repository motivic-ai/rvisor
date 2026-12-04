use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{GuestRam, Kvm, MachineArch, dirty_page_bytes};
use rvisor_vivid::arm64::layout::{
    GIC_DIST_ADDR, GIC_REDIST_ADDR, IPA_LIMIT, MIN_RAM_BYTES, device_memory_start,
};
use rvisor_vivid::arm64::{
    AgentChannelConfig, Arm64Machine, ConsoleConfig, ExtraDevices, MachineConfig, MachineExit,
    Mapped, MappedResolver,
};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::pmem::PMEM_ALIGN;
use rvisor_vivid::{GuestAddress, console};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

// Deadlines sized for KVM running inside QEMU TCG emulated EL2.
pub(crate) const TINY_DEADLINE: Duration = Duration::from_secs(60);
pub(crate) const PAUSE_DEADLINE: Duration = Duration::from_secs(60);
pub(crate) const LINUX_BOOT_DEADLINE: Duration = Duration::from_secs(300);
pub(crate) const LINUX_CMD_DEADLINE: Duration = Duration::from_secs(120);

pub(crate) const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const UNCLAIMED_MMIO_ADDR: u64 = 0x0b00_0000;
pub(crate) const NISV_FAULT_ADDR: u64 = 0x0b00_0120;

// ---------------------------------------------------------------------------
// Test isolation helpers
// ---------------------------------------------------------------------------

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-arm64-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn kvm_available() -> bool {
    static SKIP_REASON: OnceLock<Option<&'static str>> = OnceLock::new();
    let reason = *SKIP_REASON.get_or_init(|| {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                return Some("/dev/kvm is not available on this host");
            }
            Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
        };
        let vm_cfg = Arm64VmConfig {
            ipa_bits: IPA_LIMIT.trailing_zeros() as u8,
            gic_dist_addr: GIC_DIST_ADDR.raw(),
            gic_redist_addr: GIC_REDIST_ADDR.raw(),
        };
        match Arm64::build(&kvm, &vm_cfg, &[Arm64VcpuConfig]) {
            Ok(_) => None,
            Err(PlatformError::Unsupported) => {
                Some("arm64 KVM with GICv3/PSCI/NISV is unsupported on this host")
            }
            Err(err) => panic!("unexpected Arm64::build() error: {err:?}"),
        }
    });
    if let Some(msg) = reason {
        eprintln!("skipping arm64 Vivid KVM test: {msg}");
        false
    } else {
        true
    }
}

pub(crate) fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let base = PathBuf::from(dir);
        let image = base.join("Image");
        let rootfs = base.join("rootfs.ext4");
        assert!(
            image.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            image.display()
        );
        assert!(
            rootfs.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            rootfs.display()
        );
        return Some((image, rootfs));
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/arm64-vivid");
    let image = base.join("Image");
    let rootfs = base.join("rootfs.ext4");
    if image.is_file() && rootfs.is_file() {
        Some((image, rootfs))
    } else {
        eprintln!(
            "skipping arm64 Vivid boot test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
            base.display()
        );
        None
    }
}

pub(crate) fn copy_rootfs(fixture_rootfs: &Path, tag: &str) -> (TempDir, File) {
    let dir = TempDir::new(tag);
    let dst = dir.path().join("rootfs.ext4");
    fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dst)
        .expect("open private rootfs copy");
    (dir, file)
}

pub(crate) fn read_guest_u64(machine: &Arm64Machine, addr: u64) -> u64 {
    let mut buf = [0u8; 8];
    machine
        .read_guest_memory(GuestAddress(addr), &mut buf)
        .expect("read_guest_memory u64");
    u64::from_le_bytes(buf)
}

pub(crate) fn write_all_console_input(machine: &Arm64Machine, bytes: &[u8], deadline: Instant) {
    let mut sent = 0usize;
    while sent < bytes.len() {
        let n = machine.write_console_input(&bytes[sent..]);
        if n > 0 {
            sent += n;
        } else {
            assert!(
                Instant::now() < deadline,
                "timed out queuing console input after {sent}/{} bytes",
                bytes.len()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

pub(crate) fn wait_console_after(
    machine: &Arm64Machine,
    marker: &[u8],
    needle: &[u8],
    deadline: Instant,
) -> bool {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        if let Some(pos) = snap.windows(marker.len()).position(|w| w == marker) {
            let tail = &snap[pos + marker.len()..];
            if tail.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn tiny_config(vcpus: u8) -> MachineConfig {
    MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 0,
        agent_channel: None,
        extra: Default::default(),
    }
}

pub(crate) fn guest_failure(mut machine: Arm64Machine, what: &str) -> ! {
    let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
    let exit = machine.stop();
    panic!("{what} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}");
}

pub(crate) fn file_disk(file: File, read_only: bool) -> Block<Box<dyn BlockBackend>> {
    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
    Block::new(Box::new(backend) as Box<dyn BlockBackend>, read_only, 256).expect("Block::new")
}

pub(crate) fn only_disks(disks: Vec<Block<Box<dyn BlockBackend>>>) -> ExtraDevices {
    ExtraDevices {
        disks,
        ..Default::default()
    }
}

/// A one-vCPU Linux machine on `root` with a shell on `hvc0`, and `extra` after the root disk
/// and the agent channel.
pub(crate) fn linux_config(
    root: File,
    agent_channel: Option<AgentChannelConfig>,
    extra: ExtraDevices,
) -> MachineConfig {
    MachineConfig {
        ram_bytes: GUEST_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::from("init=/sbin/vivid-init"),
        console: ConsoleConfig {
            output_capacity: 64 * 1024,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(file_disk(root, false)),
        output_capacity: 0,
        agent_channel,
        extra,
    }
}

/// Boots the Linux fixture on `rootfs_file` with a shell on `hvc0`, types `script`, waits for
/// `done` in the shell's output, reboots, and returns everything the console printed.
pub(crate) fn run_guest_script(
    image_path: &Path,
    rootfs_file: File,
    script: &str,
    done: &[u8],
) -> String {
    run_guest_script_with(
        image_path,
        rootfs_file,
        ExtraDevices::default(),
        script,
        done,
    )
}

/// As [`run_guest_script`], with `extra` attached after the root disk.
pub(crate) fn run_guest_script_with(
    image_path: &Path,
    rootfs_file: File,
    extra: ExtraDevices,
    script: &str,
    done: &[u8],
) -> String {
    let then = |_: &Arm64Machine| {};
    run_guest_script_then(image_path, rootfs_file, extra, script, done, then)
}

/// As [`run_guest_script_with`], calling `then` on the machine between the script's end and the
/// reboot.
pub(crate) fn run_guest_script_then(
    image_path: &Path,
    rootfs_file: File,
    extra: ExtraDevices,
    script: &str,
    done: &[u8],
    then: impl FnOnce(&Arm64Machine),
) -> String {
    let mut kernel = File::open(image_path).expect("open Image");

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(linux_config(rootfs_file, None, extra), &mut kernel)
        .expect("Arm64Machine::start (guest script)");

    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + LINUX_BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + LINUX_CMD_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
        guest_failure(machine, "guest shell prompt did not appear");
    }
    write_all_console_input(&machine, script.as_bytes(), deadline);
    if !machine.wait_console(done, deadline) {
        guest_failure(machine, "guest script did not finish");
    }
    then(&machine);
    let reset_deadline = Instant::now() + LINUX_CMD_DEADLINE;
    write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
    if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
        guest_failure(machine, "reboot -f did not reset the machine");
    }
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    machine.stop();
    text
}

/// Creates `path` as a zero-filled disk of `sectors` sectors with `line` at each of `marked`
/// sectors, for a guest to read back.
pub(crate) fn create_marked_disk(path: &Path, sectors: u64, marked: &[(u64, &str)]) {
    let file = File::create_new(path).expect("create disk file");
    file.set_len(sectors * 512).expect("size disk file");
    for &(sector, line) in marked {
        file.write_all_at(line.as_bytes(), sector * 512)
            .expect("write disk marker");
    }
}

pub(crate) fn open_disk(path: &Path, writable: bool) -> File {
    OpenOptions::new()
        .read(true)
        .write(writable)
        .open(path)
        .expect("open disk file")
}

/// The text at the start of `sector`, up to its first NUL.
pub(crate) fn disk_line(path: &Path, sector: u64) -> String {
    let mut buf = [0u8; 512];
    open_disk(path, false)
        .read_exact_at(&mut buf, sector * 512)
        .expect("read disk sector");
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// The name Linux gives its `index`th virtio disk: `vda` to `vdz`, then `vdaa`.
pub(crate) fn virtio_disk_name(index: usize) -> String {
    let letter = |n: usize| char::from(b'a' + n as u8);
    if index < 26 {
        format!("vd{}", letter(index))
    } else {
        format!("vd{}{}", letter(index / 26 - 1), letter(index % 26))
    }
}

/// Whether this host lets a process watch its own memory for first touches.
pub(crate) fn missing_watch_available() -> bool {
    let ram = GuestRam::reserve(PMEM_ALIGN).expect("reserve");
    match ram.watch_missing(&[(0, PMEM_ALIGN)], |_, _| Ok(())) {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 Vivid missing-memory test: no kernel-mode userfaultfd");
            false
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    }
}

/// What `save_mapped` handed over for one device, in the order given.
pub(crate) type Captured = Vec<(u64, Vec<u8>)>;

/// Runs `save_mapped` on a paused machine and checks the shape of what it hands over: whole host
/// pages inside the device, in ascending order.
pub(crate) fn capture_mapped(machine: &Arm64Machine, index: usize, len: u64) -> Captured {
    let page = dirty_page_bytes();
    let mut captured = Captured::new();
    let mut end = 0;
    machine
        .save_mapped(index, &mut |offset, bytes| {
            let bytes_len = bytes.len() as u64;
            assert!(
                offset >= end
                    && offset.is_multiple_of(page)
                    && bytes_len != 0
                    && bytes_len.is_multiple_of(page)
                    && offset + bytes_len <= len,
                "save_mapped gave {offset:#x}+{bytes_len:#x} after {end:#x} of {len:#x}"
            );
            end = offset + bytes_len;
            captured.push((offset, bytes.to_vec()));
            Ok(())
        })
        .expect("save_mapped");
    captured
}

pub(crate) fn overlay(image: &mut [u8], captured: &Captured) {
    for (offset, bytes) in captured {
        image[*offset as usize..][..bytes.len()].copy_from_slice(bytes);
    }
}

pub(crate) fn captured_holds(captured: &Captured, needle: &[u8]) -> bool {
    captured
        .iter()
        .any(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == needle))
}

/// The memory of the `index`th mapped device of a machine whose devices are `lens` long.
pub(crate) fn read_mapped(machine: &Arm64Machine, lens: &[u64], index: usize) -> Vec<u8> {
    let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
    let before: u64 = lens[..index].iter().sum();
    let mut memory = vec![0u8; lens[index] as usize];
    machine
        .read_guest_memory(
            start.checked_add(before).expect("mapped device address"),
            &mut memory,
        )
        .expect("read a mapped device's memory");
    memory
}

pub(crate) const RESTORE_UNIT: u64 = 64 * 1024;

/// A resolver for memory that reads as `file` with `captured` over it. A 64 KiB unit that holds
/// a captured page is copied in, any other is mapped from the file; each unit supplied is noted
/// in `supplied` with whether it was copied.
pub(crate) fn restoring_resolver(
    file: File,
    captured: &Captured,
    supplied: &Arc<Mutex<Vec<(u64, bool)>>>,
) -> MappedResolver {
    let captured = captured.clone();
    let supplied = Arc::clone(supplied);
    Box::new(move |memory, offset, _| {
        let unit = offset - offset % RESTORE_UNIT;
        let mut bytes = vec![0u8; RESTORE_UNIT as usize];
        file.read_exact_at(&mut bytes, unit)
            .map_err(|_| PlatformError::InvalidArgument)?;
        let mut copied = false;
        for (start, page) in &captured {
            let end = start + page.len() as u64;
            let (from, to) = ((*start).max(unit), end.min(unit + RESTORE_UNIT));
            if from < to {
                bytes[(from - unit) as usize..(to - unit) as usize]
                    .copy_from_slice(&page[(from - start) as usize..(to - start) as usize]);
                copied = true;
            }
        }
        supplied.lock().expect("supplied").push((unit, copied));
        if copied {
            memory.fill(unit, &bytes)
        } else {
            memory.map_piece(unit, file.as_fd(), unit, RESTORE_UNIT)
        }
    })
}

pub(crate) fn mapped_cfg(root: File, mapped: Vec<Mapped>) -> MachineConfig {
    let extra = ExtraDevices {
        mapped,
        ..Default::default()
    };
    linux_config(root, None, extra)
}

// ---------------------------------------------------------------------------
// Snapshot/restore test helpers
// ---------------------------------------------------------------------------

pub(crate) struct CountingReader<'a> {
    pub(crate) inner: Cursor<&'a [u8]>,
    pub(crate) bytes_read: usize,
}

impl<'a> CountingReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            inner: Cursor::new(data),
            bytes_read: 0,
        }
    }
}

impl Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read += n;
        Ok(n)
    }
}

pub(crate) struct SliceBlockBackend {
    pub(crate) disk: Arc<Vec<u8>>,
}

impl BlockBackend for SliceBlockBackend {
    fn len(&self) -> u64 {
        self.disk.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        let slice = self
            .disk
            .get(start..end)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "past end of disk"))?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only disk",
        ))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn make_pattern_disk(sectors: usize) -> Vec<u8> {
    let mut disk = vec![0u8; sectors * 512];
    for s in 0..sectors {
        for w in 0..64usize {
            let val: u64 = ((s as u64 + 1) << 40)
                ^ ((w as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
                ^ 0x517c_c1b7_2722_0a95;
            let off = s * 512 + w * 8;
            disk[off..off + 8].copy_from_slice(&val.to_le_bytes());
        }
    }
    disk
}

pub(crate) fn make_block(
    disk: &Arc<Vec<u8>>,
    read_only: bool,
    queue_size: u16,
) -> Block<Box<dyn BlockBackend>> {
    Block::new(
        Box::new(SliceBlockBackend {
            disk: Arc::clone(disk),
        }) as Box<dyn BlockBackend>,
        read_only,
        queue_size,
    )
    .expect("Block::new")
}

pub(crate) fn snapshot_section_bounds(blob: &[u8]) -> [(usize, usize); 5] {
    let mut pos = 44usize;
    let mut bounds = [(0usize, 0usize); 5];
    for slot in &mut bounds {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().expect("section len")) as usize;
        let start = pos + 4;
        let end = start + len;
        *slot = (start, end);
        pos = end;
    }
    assert_eq!(pos, blob.len(), "snapshot sections must cover entire blob");
    bounds
}

pub(crate) fn wait_console_line_containing(
    machine: &mut Arm64Machine,
    prefix: &str,
    suffix: &str,
    deadline: Instant,
    context: &str,
) -> String {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        let text = String::from_utf8_lossy(&snap);
        for raw_line in text.split('\n') {
            let line = raw_line.trim_end_matches('\r');
            if let Some(start) = line.find(prefix) {
                let rest = &line[start..];
                if let Some(end) = rest.find(suffix) {
                    return rest[..end + suffix.len()].to_owned();
                }
            }
        }
        if Instant::now() >= deadline {
            let hvc = String::from_utf8_lossy(&snap).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "timed out waiting for {context} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn wait_prompt_after(
    machine: &mut Arm64Machine,
    marker: &[u8],
    deadline: Instant,
    context: &str,
) {
    if !wait_console_after(machine, marker, b"# ", deadline) {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!(
            "timed out waiting for shell prompt after {context} \
             (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- serial ---\n{ser}"
        );
    }
}

pub(crate) fn extract_field<'a>(line: &'a str, key: &str) -> &'a str {
    for part in line.split(':') {
        if let Some(val) = part.strip_prefix(key) {
            return val;
        }
    }
    panic!("missing field {key:?} in line {line:?}");
}
