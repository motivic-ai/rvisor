//! Integration and device tests for the x86-64 Vivid guest agent channel (`/dev/hvc1`).

#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::{BackingRegistry, GuestRam, Kvm, LinuxHost};
use rvisor_vivid::agent_channel::{AgentChannel, AgentChannelConfig};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console::{self, RX_QUEUE, TX_QUEUE};
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
    STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::VIRTQ_DESC_F_WRITE;
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
};
use rvisor_vivid::{EM_X86_64, Error, GuestAddress, GuestMemory, Interrupt, MmioTransport};

const BOOT_DEADLINE: Duration = Duration::from_secs(60);
const IO_DEADLINE: Duration = Duration::from_secs(45);
const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;

// Base64 of all 256 byte values 0x00..=0xff in ascending order.
const ALL_256_BYTES_B64: &str = "\
AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4v\
MDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5f\
YGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6P\
kJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/\
wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v\
8PHy8/T19vf4+fr7/P3+/w==";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-agent-ch-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct MachineGuard(Option<X86_64Machine>);

impl MachineGuard {
    fn new(machine: X86_64Machine) -> Self {
        Self(Some(machine))
    }

    fn as_ref(&self) -> &X86_64Machine {
        self.0.as_ref().expect("machine present")
    }

    fn as_mut(&mut self) -> &mut X86_64Machine {
        self.0.as_mut().expect("machine present")
    }

    fn stop(&mut self) -> MachineExit {
        self.0.take().expect("machine present").stop()
    }
}

impl Drop for MachineGuard {
    fn drop(&mut self) {
        if let Some(mut m) = self.0.take() {
            let _ = m.stop();
        }
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn kvm_available() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid agent channel test: /dev/kvm is not available on this host");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let base = PathBuf::from(dir);
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        assert!(
            vmlinux.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            vmlinux.display()
        );
        assert!(
            rootfs.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            rootfs.display()
        );
        return Some((vmlinux, rootfs));
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
    let vmlinux = base.join("vmlinux");
    let rootfs = base.join("rootfs.ext4");
    if vmlinux.is_file() && rootfs.is_file() {
        Some((vmlinux, rootfs))
    } else {
        eprintln!(
            "skipping Vivid agent channel test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
            base.display()
        );
        None
    }
}

fn copy_rootfs(fixture_rootfs: &Path, tag: &str) -> (TempDir, File) {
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

/// Measures how many bytes one `UnixStream::pair()` buffers on this host before `WouldBlock`.
fn probe_unix_socket_capacity() -> usize {
    let (mut tx, _rx) = UnixStream::pair().expect("UnixStream::pair");
    tx.set_nonblocking(true).expect("set_nonblocking");
    let chunk = [0x5au8; 4096];
    let mut total = 0usize;
    loop {
        match tx.write(&chunk) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if total >= 64 * 1024 * 1024 {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("probe_unix_socket_capacity write failed: {e}"),
        }
    }
    total
}

fn assert_bytes_eq(got: &[u8], expected: &[u8], ctx: &str) {
    assert_eq!(
        got.len(),
        expected.len(),
        "{ctx}: length mismatch (got {}, expected {})",
        got.len(),
        expected.len()
    );
    if got != expected {
        let pos = got
            .iter()
            .zip(expected.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        let end = (pos + 32).min(got.len());
        panic!(
            "{ctx}: first byte mismatch at offset {pos} of {}\n  got:      {:02x?}\n  expected: {:02x?}",
            got.len(),
            &got[pos..end],
            &expected[pos..end]
        );
    }
}

fn output_tail(bytes: &[u8]) -> String {
    const MAX_TAIL: usize = 4096;
    let start = bytes.len().saturating_sub(MAX_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn write_all_console_input(
    machine: &mut X86_64Machine,
    bytes: &[u8],
    deadline: Instant,
    context: &str,
) {
    let mut sent = 0usize;
    while sent < bytes.len() {
        let n = machine.write_console_input(&bytes[sent..]);
        if n > 0 {
            sent += n;
        } else {
            if Instant::now() >= deadline {
                let hvc = output_tail(&machine.console_output().snapshot());
                let ser = output_tail(&machine.serial_output().snapshot());
                let exit = machine.stop();
                panic!(
                    "timed out queuing console input for {context} after {sent}/{} bytes \
                     (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}",
                    bytes.len()
                );
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn wait_console_after(
    machine: &X86_64Machine,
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

fn wait_console_needle(machine: &mut X86_64Machine, needle: &[u8], deadline: Instant, ctx: &str) {
    if !machine.wait_console(needle, deadline) {
        let hvc = output_tail(&machine.console_output().snapshot());
        let ser = output_tail(&machine.serial_output().snapshot());
        let exit = machine.stop();
        panic!(
            "timed out waiting for {:?} during {ctx} (exit={exit:?})\n\
             --- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}",
            String::from_utf8_lossy(needle)
        );
    }
}

fn console_config() -> ConsoleConfig {
    ConsoleConfig {
        output_capacity: 64 * 1024,
        input_capacity: 4096,
        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
    }
}

fn boot_fixture(
    vmlinux_path: &Path,
    rootfs_path: &Path,
    agent_channel: Option<AgentChannelConfig>,
    tag: &str,
) -> (TempDir, MachineGuard, Option<UnixStream>) {
    boot_fixture_with_disks(vmlinux_path, rootfs_path, agent_channel, tag, |_| {
        Vec::new()
    })
}

/// As [`boot_fixture`], with the disks `extra_disks` makes in the test's directory attached.
fn boot_fixture_with_disks(
    vmlinux_path: &Path,
    rootfs_path: &Path,
    agent_channel: Option<AgentChannelConfig>,
    tag: &str,
    extra_disks: impl FnOnce(&Path) -> Vec<Block<Box<dyn BlockBackend>>>,
) -> (TempDir, MachineGuard, Option<UnixStream>) {
    let (tmp, rootfs_file) = copy_rootfs(rootfs_path, tag);
    let disks = extra_disks(tmp.path());
    let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
    let mut kernel = File::open(vmlinux_path).expect("open vmlinux");

    let prepared = X86_64Machine::build(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: console_config(),
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel,
            extra: ExtraDevices {
                disks,
                ..Default::default()
            },
        },
        &mut kernel,
    )
    .expect("X86_64Machine::build");

    let sock = prepared.take_agent_channel();
    assert_eq!(
        sock.is_some(),
        agent_channel.is_some(),
        "take_agent_channel presence must match config"
    );
    assert!(
        prepared.take_agent_channel().is_none(),
        "take_agent_channel must hand out the socket at most once"
    );

    let t0 = Instant::now();
    let machine = prepared.start().expect("PreparedMachine::start");
    assert!(
        machine.take_agent_channel().is_none(),
        "Machine::take_agent_channel must be None after PreparedMachine::take_agent_channel"
    );
    let mut guard = MachineGuard::new(machine);

    let deadline = t0 + BOOT_DEADLINE;
    wait_console_needle(guard.as_mut(), b"VIVID-FIXTURE-READY", deadline, "boot");
    if !wait_console_after(guard.as_ref(), b"VIVID-FIXTURE-READY", b"# ", deadline) {
        let hvc = output_tail(&guard.as_ref().console_output().snapshot());
        let exit = guard.stop();
        panic!("shell prompt did not appear (exit={exit:?})\n--- hvc0 tail ---\n{hvc}");
    }

    (tmp, guard, sock)
}

/// Opens `/dev/hvc1` on shell fd 3 and puts it into raw mode (`stty raw -echo <&3`).
///
/// Keeping fd 3 open prevents Linux's `hvc_console` tty driver from resetting termios back to the
/// default cooked line discipline on close.
fn open_hvc1_raw_fd3(machine: &mut X86_64Machine, deadline: Instant) {
    let cmd = "exec 3<>/dev/hvc1 && stty raw -echo <&3 && echo \"HVC1\"\"_RAW_OK\"\n";
    write_all_console_input(machine, cmd.as_bytes(), deadline, "open hvc1 raw fd3");
    wait_console_needle(machine, b"HVC1_RAW_OK", deadline, "open hvc1 raw fd3");
}

fn read_exact_deadline(sock: &mut UnixStream, mut buf: &mut [u8], deadline: Instant, ctx: &str) {
    let total = buf.len();
    let mut got = 0usize;
    while !buf.is_empty() {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out reading {ctx}: got {got}/{total} bytes"
        );
        sock.set_read_timeout(Some(rem))
            .expect("set_read_timeout on agent socket");
        match sock.read(buf) {
            Ok(0) => panic!("unexpected EOF reading {ctx}: got {got}/{total} bytes"),
            Ok(n) => {
                got += n;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out reading {ctx}: got {got}/{total} bytes"
                );
            }
            Err(e) => panic!("read error during {ctx} after {got}/{total} bytes: {e}"),
        }
    }
}

fn write_all_deadline(sock: &mut UnixStream, mut buf: &[u8], deadline: Instant, ctx: &str) {
    let total = buf.len();
    let mut sent = 0usize;
    while !buf.is_empty() {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out writing {ctx}: sent {sent}/{total} bytes"
        );
        sock.set_write_timeout(Some(rem))
            .expect("set_write_timeout on agent socket");
        match sock.write(buf) {
            Ok(0) => panic!("zero-byte write during {ctx}: sent {sent}/{total} bytes"),
            Ok(n) => {
                sent += n;
                buf = &buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                assert!(
                    Instant::now() < deadline,
                    "timed out writing {ctx}: sent {sent}/{total} bytes"
                );
            }
            Err(e) => panic!("write error during {ctx} after {sent}/{total} bytes: {e}"),
        }
    }
}

/// Pure-Rust SHA-256 hex digest matching `busybox sha256sum`.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use core::fmt::Write as _;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

/// Builds a binary-clean 65,600-byte pattern (16 tagged 4,100-byte blocks, each containing a
/// 4-byte ASCII block tag followed by 16 copies of `0x00..=0xff`).
fn tagged_64k_pattern() -> Vec<u8> {
    let mut out = Vec::with_capacity(16 * (4 + 4096));
    for idx in 0u8..16 {
        let hex_digit = if idx < 10 {
            b'0' + idx
        } else {
            b'a' + (idx - 10)
        };
        out.extend_from_slice(&[b'B', b'L', b'K', hex_digit]);
        for _ in 0..16 {
            for b in 0u8..=255 {
                out.push(b);
            }
        }
    }
    out
}

fn repeat_tagged_64k(copies: usize) -> Vec<u8> {
    let block = tagged_64k_pattern();
    let mut out = Vec::with_capacity(block.len() * copies);
    for _ in 0..copies {
        out.extend_from_slice(&block);
    }
    out
}

/// Has the guest create `path` matching [`tagged_64k_pattern`] using BusyBox `base64`.
fn guest_create_tagged_64k(machine: &mut X86_64Machine, path: &str, deadline: Instant) {
    let cmd = format!(
        "busybox base64 -d > /tmp/b256 <<'EOF'\n{ALL_256_BYTES_B64}\nEOF\n\
         cat /tmp/b256 /tmp/b256 /tmp/b256 /tmp/b256 > /tmp/b1k && \
         cat /tmp/b1k /tmp/b1k /tmp/b1k /tmp/b1k > /tmp/b4k && \
         : > {path} && \
         for i in 0 1 2 3 4 5 6 7 8 9 a b c d e f; do \
           busybox printf 'BLK%s' \"$i\" >> {path} && cat /tmp/b4k >> {path}; \
         done && echo \"GEN64K\"\"_OK\"\n"
    );
    write_all_console_input(machine, cmd.as_bytes(), deadline, "generate 64k pattern");
    wait_console_needle(machine, b"GEN64K_OK", deadline, "generate 64k pattern");
}

/// Builds a binary-clean host->guest payload of `len` bytes containing every byte value `0..=255`
/// with per-256-byte-block variation.
fn host_rx_pattern(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let block = (i / 256) as u8;
        let offset = (i % 256) as u8;
        out.push(offset ^ block.wrapping_mul(37).wrapping_add(13));
    }
    out
}

/// Number of 65,600-byte blocks needed to exceed `probe_unix_socket_capacity()` comfortably.
fn backpressure_64k_copies() -> usize {
    let cap = probe_unix_socket_capacity();
    let target = (cap.saturating_mul(2)).max(1024 * 1024);
    let block_len = 16 * (4 + 4096);
    target.div_ceil(block_len).max(16)
}

/// Builds a minimal x86-64 ELF that immediately executes `hlt` on vCPU 0.
fn minimal_hlt_elf() -> Vec<u8> {
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const CODE_OFF: usize = 0x200;
    const ENTRY: u64 = 0x10_0000;
    // `cli; hlt; jmp $-2`
    let code: [u8; 4] = [0xfa, 0xf4, 0xeb, 0xfd];
    let mut img = vec![0u8; CODE_OFF + code.len()];
    img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    img[4] = 2;
    img[5] = 1;
    img[6] = 1;
    img[16..18].copy_from_slice(&2u16.to_le_bytes());
    img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    img[20..24].copy_from_slice(&1u32.to_le_bytes());
    img[24..32].copy_from_slice(&ENTRY.to_le_bytes());
    img[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
    img[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
    img[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
    img[56..58].copy_from_slice(&1u16.to_le_bytes());
    img[EHDR_SIZE..EHDR_SIZE + 4].copy_from_slice(&1u32.to_le_bytes());
    img[EHDR_SIZE + 8..EHDR_SIZE + 16].copy_from_slice(&(CODE_OFF as u64).to_le_bytes());
    img[EHDR_SIZE + 16..EHDR_SIZE + 24].copy_from_slice(&ENTRY.to_le_bytes());
    img[EHDR_SIZE + 24..EHDR_SIZE + 32].copy_from_slice(&ENTRY.to_le_bytes());
    img[EHDR_SIZE + 32..EHDR_SIZE + 40].copy_from_slice(&(code.len() as u64).to_le_bytes());
    img[EHDR_SIZE + 40..EHDR_SIZE + 48].copy_from_slice(&0x1000u64.to_le_bytes());
    img[CODE_OFF..CODE_OFF + code.len()].copy_from_slice(&code);
    img
}

// ---------------------------------------------------------------------------
// Test 1: Both directions, Linux guest (binary-clean, all 256 byte values).
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_both_directions_linux_guest() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (_tmp, mut machine, sock) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "both-dirs",
    );
    let mut sock = sock.expect("agent channel socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);

    // Guest -> Host: multi-KiB binary pattern containing all 256 byte values.
    let expected_tx = tagged_64k_pattern();
    let tx_cmd = "(cat /tmp/tx64k >&3 && echo \"TX_BOTH\"\"_DONE\") &\n";
    write_all_console_input(machine.as_mut(), tx_cmd.as_bytes(), deadline, "guest tx");

    let mut received = vec![0u8; expected_tx.len()];
    read_exact_deadline(&mut sock, &mut received, deadline, "guest->host 64k");
    assert_bytes_eq(&received, &expected_tx, "guest->host 64k");
    wait_console_needle(machine.as_mut(), b"TX_BOTH_DONE", deadline, "guest tx done");

    // Host -> Guest: multi-KiB binary pattern containing all 256 byte values.
    let rx_payload = host_rx_pattern(65_600);
    let rx_sha = sha256_hex(&rx_payload);
    let rx_cmd = format!(
        "(echo \"RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        rx_payload.len()
    );
    write_all_console_input(machine.as_mut(), rx_cmd.as_bytes(), deadline, "guest rx");

    write_all_deadline(&mut sock, &rx_payload, deadline, "host->guest 64k");
    let expected_marker = format!("RX_SHA={rx_sha}");
    wait_console_needle(
        machine.as_mut(),
        expected_marker.as_bytes(),
        deadline,
        "host->guest sha256",
    );

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 2: Backpressure in both directions (no drops, blocks until drained).
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_backpressure_both_directions() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (_tmp, mut machine, sock) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "backpressure",
    );
    let mut sock = sock.expect("agent channel socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);

    let copies = backpressure_64k_copies();
    let expected_tx = repeat_tagged_64k(copies);

    // Direction 1: Guest -> Host backpressure (> host Unix socket buffer).
    let tx_cmd = format!(
        "(echo \"BP_TX\"\"_START\"; i=0; while [ $i -lt {copies} ]; do cat /tmp/tx64k >&3; i=$((i+1)); echo \"BP_TX\"\"_I\"; done; echo \"BP_TX\"\"_DONE\") &\n"
    );
    write_all_console_input(machine.as_mut(), tx_cmd.as_bytes(), deadline, "bp tx start");
    wait_console_needle(machine.as_mut(), b"BP_TX_START", deadline, "bp tx start");

    // Wait while NOT reading from `sock`. The guest reports each copy it has written: it must
    // stop short of the last one and then make no further progress, rather than drop bytes and
    // reach BP_TX_DONE.
    let copies_written = |machine: &MachineGuard| {
        let snap = machine.as_ref().console_output().snapshot();
        assert!(
            !snap
                .windows(b"BP_TX_DONE".len())
                .any(|w| w == b"BP_TX_DONE"),
            "guest write must block under backpressure before embedder reads"
        );
        snap.windows(b"BP_TX_I".len())
            .filter(|w| *w == b"BP_TX_I")
            .count()
    };
    thread::sleep(Duration::from_millis(400));
    let written_then = copies_written(&machine);
    thread::sleep(Duration::from_millis(300));
    let written_later = copies_written(&machine);
    assert!(written_then < copies, "guest wrote every copy unread");
    assert_eq!(
        written_later, written_then,
        "guest kept writing while the embedder was not reading"
    );

    let mut received = vec![0u8; expected_tx.len()];
    read_exact_deadline(&mut sock, &mut received, deadline, "bp guest->host");
    assert_eq!(
        sha256_hex(&received),
        sha256_hex(&expected_tx),
        "bp guest->host sha256 mismatch"
    );
    assert_bytes_eq(&received, &expected_tx, "bp guest->host");
    wait_console_needle(machine.as_mut(), b"BP_TX_DONE", deadline, "bp tx done");

    // Direction 2: Host -> Guest backpressure (> socket buffer + guest RX ring).
    let rx_payload = host_rx_pattern(expected_tx.len() + 256 * 1024);
    let rx_sha = sha256_hex(&rx_payload);
    let write_done = Arc::new(AtomicBool::new(false));
    let write_done_bg = Arc::clone(&write_done);
    let mut sock_writer = sock.try_clone().expect("clone agent socket");
    let rx_payload_bg = rx_payload.clone();
    let writer = thread::spawn(move || {
        write_all_deadline(&mut sock_writer, &rx_payload_bg, deadline, "bp host->guest");
        write_done_bg.store(true, Ordering::Release);
    });

    // Give the writer time to fill the socket and RX ring while the guest is not reading hvc1.
    thread::sleep(Duration::from_millis(300));
    assert!(
        !write_done.load(Ordering::Acquire),
        "host write must block under backpressure before guest reads /dev/hvc1"
    );

    let rx_cmd = format!(
        "echo \"BP_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)\n",
        rx_payload.len()
    );
    write_all_console_input(machine.as_mut(), rx_cmd.as_bytes(), deadline, "bp guest rx");
    let expected_rx_marker = format!("BP_RX_SHA={rx_sha}");
    wait_console_needle(
        machine.as_mut(),
        expected_rx_marker.as_bytes(),
        deadline,
        "bp host->guest sha256",
    );
    writer.join().expect("host writer thread");
    assert!(write_done.load(Ordering::Acquire));

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 3: hvc0 is untouched with channel present, and disabled has no hvc1.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_hvc0_untouched_and_disabled_has_no_hvc1() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    // With agent channel enabled: hvc0 works and /dev/hvc1 opens cleanly.
    {
        let (_tmp, mut machine, sock) = boot_fixture(
            &vmlinux,
            &rootfs,
            Some(AgentChannelConfig::default()),
            "hvc0-with",
        );
        assert!(sock.is_some());
        assert_eq!(
            machine
                .as_ref()
                .cmdline()
                .matches("virtio_mmio.device=")
                .count(),
            3,
            "expected 3 virtio-mmio devices (console, root disk, agent channel)"
        );
        let deadline = Instant::now() + IO_DEADLINE;
        let cmd = "echo HVC0_WORKS_$((6*7)) && (: < /dev/hvc1) && ls /sys/bus/virtio/devices/virtio2 >/dev/null && echo \"HAS_HVC1\"\"_OK\"\n";
        write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "check hvc1");
        wait_console_needle(machine.as_mut(), b"HVC0_WORKS_42", deadline, "hvc0 works");
        wait_console_needle(machine.as_mut(), b"HAS_HVC1_OK", deadline, "has hvc1");
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }

    // Without agent channel: hvc0 works, there is no second virtio console device in sysfs, and
    // opening `/dev/hvc1` fails (Linux's `hvc_driver` pre-populates `/dev/hvc0..7` in devtmpfs
    // without `TTY_DRIVER_DYNAMIC_DEV`, so the node exists but open returns ENODEV).
    {
        let (_tmp, mut machine, sock) = boot_fixture(&vmlinux, &rootfs, None, "hvc0-without");
        assert!(sock.is_none());
        assert_eq!(
            machine
                .as_ref()
                .cmdline()
                .matches("virtio_mmio.device=")
                .count(),
            2,
            "expected 2 virtio-mmio devices without agent channel"
        );
        let deadline = Instant::now() + IO_DEADLINE;
        let cmd = "echo \"HVC0_PLAIN\"\"_OK\" && \
                   ((: < /dev/hvc1) 2>/dev/null && echo \"UNEXPECTED\"\"_OPEN\" || echo \"NO_HVC1\"\"_OPEN_OK\") && \
                   (ls /sys/bus/virtio/devices/virtio2 2>/dev/null && echo \"UNEXPECTED\"\"_V2\" || echo \"NO_V2\"\"_OK\")\n";
        write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "check no hvc1");
        wait_console_needle(machine.as_mut(), b"HVC0_PLAIN_OK", deadline, "hvc0 plain");
        wait_console_needle(
            machine.as_mut(),
            b"NO_HVC1_OPEN_OK",
            deadline,
            "no hvc1 open",
        );
        wait_console_needle(machine.as_mut(), b"NO_V2_OK", deadline, "no virtio2");
        let snap = machine.as_ref().console_output().snapshot();
        assert!(
            !snap
                .windows(b"UNEXPECTED_OPEN".len())
                .any(|w| w == b"UNEXPECTED_OPEN"),
            "opening /dev/hvc1 must fail when agent channel is disabled"
        );
        assert!(
            !snap
                .windows(b"UNEXPECTED_V2".len())
                .any(|w| w == b"UNEXPECTED_V2"),
            "virtio2 must not exist when agent channel is disabled"
        );
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }
}

// ---------------------------------------------------------------------------
// Test 4a: Clean ends (embedder close during guest write; stop during blocked read).
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_ends_cleanly_on_peer_close_and_machine_stop() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    // Case A: machine stops while embedder is blocked in a read -> returns EOF within deadline.
    {
        let (_tmp, mut machine, sock) = boot_fixture(
            &vmlinux,
            &rootfs,
            Some(AgentChannelConfig::default()),
            "end-stop",
        );
        let mut sock = sock.expect("agent socket");
        let mut sock_for_write = sock.try_clone().expect("clone agent socket");
        let deadline = Instant::now() + IO_DEADLINE;
        open_hvc1_raw_fd3(machine.as_mut(), deadline);

        let reader = thread::spawn(move || {
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .expect("set_read_timeout");
            let mut buf = [0u8; 64];
            sock.read(&mut buf)
        });
        thread::sleep(Duration::from_millis(150));

        // Stop without dropping the machine, so that the end of file below comes from the stop.
        assert_eq!(machine.as_mut().stop(), MachineExit::Stopped);
        let res = reader.join().expect("reader thread joined");
        assert_eq!(
            res.expect("read must return Ok(0) on stop"),
            0,
            "blocked embedder read must return EOF on machine stop"
        );
        assert!(
            sock_for_write.write(b"after-stop").is_err(),
            "embedder write must fail after machine stop"
        );
    }

    // Case B: embedder closes while guest writes > socket buffer -> guest does not hang and hvc0
    // keeps answering.
    {
        let (_tmp, mut machine, sock) = boot_fixture(
            &vmlinux,
            &rootfs,
            Some(AgentChannelConfig::default()),
            "end-close",
        );
        let sock = sock.expect("agent socket");
        let deadline = Instant::now() + IO_DEADLINE;
        open_hvc1_raw_fd3(machine.as_mut(), deadline);
        guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);
        let copies = backpressure_64k_copies();

        let tx_cmd = format!(
            "(echo \"CLOSE_TX\"\"_START\"; i=0; while [ $i -lt {copies} ]; do cat /tmp/tx64k; i=$((i+1)); done >&3; echo \"GUEST_TX\"\"_UNBLOCKED\") &\n"
        );
        write_all_console_input(
            machine.as_mut(),
            tx_cmd.as_bytes(),
            deadline,
            "tx before close",
        );
        wait_console_needle(
            machine.as_mut(),
            b"CLOSE_TX_START",
            deadline,
            "tx before close start",
        );
        thread::sleep(Duration::from_millis(250));

        // Drop the embedder's end while guest is blocked writing.
        drop(sock);

        wait_console_needle(
            machine.as_mut(),
            b"GUEST_TX_UNBLOCKED",
            deadline,
            "guest unblocked after embedder close",
        );
        write_all_console_input(
            machine.as_mut(),
            b"echo \"HVC0_STILL\"\"_ALIVE\"\n",
            deadline,
            "hvc0 after peer close",
        );
        wait_console_needle(
            machine.as_mut(),
            b"HVC0_STILL_ALIVE",
            deadline,
            "hvc0 after peer close",
        );
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }
}

// ---------------------------------------------------------------------------
// Test 4b: 20 start-and-stop cycles in an isolated child with zero leaks.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_20_start_stop_cycles_no_thread_or_fd_leak() {
    const HELPER_ENV: &str = "RVISOR_VIVID_AGENT_LEAK_HELPER";
    const DEADLINE_SECS: u64 = 60;

    if std::env::var_os(HELPER_ENV).is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let child = Command::new(exe)
            .env(HELPER_ENV, "1")
            .args([
                "--exact",
                "agent_channel_20_start_stop_cycles_no_thread_or_fd_leak",
                "--test-threads=1",
                "--nocapture",
            ])
            .spawn()
            .expect("spawn isolated leak-check helper");
        let mut guard = ChildGuard(Some(child));
        let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);
        let status = loop {
            if let Some(st) = guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
            {
                guard.0 = None;
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "isolated leak-check helper timed out after {DEADLINE_SECS}s"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "isolated leak-check helper failed: {status}"
        );
        return;
    }

    if !kvm_available() {
        return;
    }

    let elf = minimal_hlt_elf();
    let count_dir = |path: &str| -> usize {
        fs::read_dir(path)
            .expect("read_dir")
            .filter_map(Result::ok)
            .count()
    };

    let run_cycle = |take_socket: bool| {
        let cfg = MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: None,
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig::default()),
            extra: Default::default(),
        };
        let mut machine =
            X86_64Machine::start(cfg, &mut Cursor::new(&elf)).expect("start cycle machine");
        let maybe_sock = if take_socket {
            let s = machine.take_agent_channel().expect("take socket");
            Some(s)
        } else {
            None
        };
        assert_eq!(machine.stop(), MachineExit::Stopped);
        if let Some(mut s) = maybe_sock {
            s.set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set_read_timeout");
            let mut b = [0u8; 8];
            assert_eq!(s.read(&mut b).expect("eof after stop"), 0);
        }
        drop(machine);
    };

    // Warmup cycle so one-time process init is settled before counting threads and fds.
    run_cycle(true);

    let tasks_before = count_dir("/proc/self/task");
    let fds_before = count_dir("/proc/self/fd");
    let deadline = Instant::now() + Duration::from_secs(DEADLINE_SECS);

    for i in 0..20usize {
        assert!(
            Instant::now() < deadline,
            "20-cycle loop exceeded deadline at iter {i}"
        );
        run_cycle(i % 2 == 0);
    }

    let tasks_after = count_dir("/proc/self/task");
    let fds_after = count_dir("/proc/self/fd");
    assert_eq!(
        tasks_after, tasks_before,
        "thread leak across 20 agent-channel cycles: before={tasks_before}, after={tasks_after}"
    );
    assert_eq!(
        fds_after, fds_before,
        "fd leak across 20 agent-channel cycles: before={fds_before}, after={fds_after}"
    );
}

// ---------------------------------------------------------------------------
// Test 5: Pause and resume keep bytes in both directions without loss/dup.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_pause_resume_preserves_bytes_in_both_directions() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (_tmp, mut machine, sock) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "pause-resume",
    );
    let mut sock = sock.expect("agent socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    guest_create_tagged_64k(machine.as_mut(), "/tmp/tx64k", deadline);

    let copies = backpressure_64k_copies();
    let expected_tx = repeat_tagged_64k(copies);
    let rx_payload = host_rx_pattern(524_800);
    let rx_sha = sha256_hex(&rx_payload);

    // Start guest TX (> socket buffer so TX holds an in-flight chain across pause) and guest RX.
    let cmd = format!(
        "(echo \"PAUSE_IO\"\"_START\"; i=0; while [ $i -lt {copies} ]; do cat /tmp/tx64k; i=$((i+1)); done >&3 && echo \"PAUSE_TX\"\"_DONE\") &\n\
         (echo \"PAUSE_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        rx_payload.len()
    );
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "start pause io");
    wait_console_needle(
        machine.as_mut(),
        b"PAUSE_IO_START",
        deadline,
        "pause io start",
    );

    // Send first quarter host->guest and wait briefly so guest TX fills the socket and holds an
    // in-flight TX chain before the first pause.
    let q1 = rx_payload.len() / 4;
    let q2 = rx_payload.len() / 2;
    write_all_deadline(&mut sock, &rx_payload[..q1], deadline, "pause rx q1");
    thread::sleep(Duration::from_millis(250));

    // Pause #1 with guest TX backpressured in flight and RX mid-stream.
    machine.as_mut().pause().expect("pause #1");
    // Queue second quarter into the host socket while paused.
    write_all_deadline(&mut sock, &rx_payload[q1..q2], deadline, "pause rx q2");
    thread::sleep(Duration::from_millis(80));
    machine.as_mut().resume();

    // Spawn writer for the second half while reading the first half of TX, then pause #2 mid-stream.
    let mut sock_writer = sock.try_clone().expect("clone sock");
    let rx_tail = rx_payload[q2..].to_vec();
    let writer = thread::spawn(move || {
        write_all_deadline(&mut sock_writer, &rx_tail, deadline, "pause rx tail");
    });

    let mut received = vec![0u8; expected_tx.len()];
    let half = expected_tx.len() / 2;
    read_exact_deadline(
        &mut sock,
        &mut received[..half],
        deadline,
        "pause tx half 1",
    );

    machine.as_mut().pause().expect("pause #2");
    thread::sleep(Duration::from_millis(80));
    machine.as_mut().resume();

    read_exact_deadline(
        &mut sock,
        &mut received[half..],
        deadline,
        "pause tx half 2",
    );
    writer.join().expect("pause writer thread");

    assert_bytes_eq(&received, &expected_tx, "guest->host bytes across pause");
    wait_console_needle(
        machine.as_mut(),
        b"PAUSE_TX_DONE",
        deadline,
        "pause tx done",
    );
    let expected_rx_marker = format!("PAUSE_RX_SHA={rx_sha}");
    wait_console_needle(
        machine.as_mut(),
        expected_rx_marker.as_bytes(),
        deadline,
        "pause rx sha256",
    );

    assert_eq!(machine.stop(), MachineExit::Stopped);
}

// ---------------------------------------------------------------------------
// Test 6: Save and restore with agent channel, in-flight refusal, and the snapshot without a channel.
// ---------------------------------------------------------------------------

#[test]
fn save_and_restore_with_and_without_agent_channel() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    let (tmp_orig, mut orig, sock_orig) = boot_fixture(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "save-restore",
    );
    let mut sock_orig = sock_orig.expect("orig agent socket");
    let deadline = Instant::now() + IO_DEADLINE;
    open_hvc1_raw_fd3(orig.as_mut(), deadline);

    // Pre-save traffic in both directions so virtqueues have non-zero indices.
    let pre_tx = b"pre-save-guest-to-host-0123456789";
    let pre_cmd = format!(
        "(busybox printf '{}' >&3 && echo \"PRE_TX\"\"_OK\") &\n",
        String::from_utf8_lossy(pre_tx)
    );
    write_all_console_input(orig.as_mut(), pre_cmd.as_bytes(), deadline, "pre tx");
    let mut got_pre = vec![0u8; pre_tx.len()];
    read_exact_deadline(&mut sock_orig, &mut got_pre, deadline, "pre tx read");
    assert_bytes_eq(&got_pre, pre_tx, "pre-save tx");
    wait_console_needle(orig.as_mut(), b"PRE_TX_OK", deadline, "pre tx ok");

    let pre_rx = b"pre-save-host-to-guest-abcdef";
    let pre_rx_sha = sha256_hex(pre_rx);
    let pre_rx_cmd = format!(
        "(echo \"PRE_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        pre_rx.len()
    );
    write_all_console_input(orig.as_mut(), pre_rx_cmd.as_bytes(), deadline, "pre rx");
    write_all_deadline(&mut sock_orig, pre_rx, deadline, "pre rx write");
    let pre_rx_marker = format!("PRE_RX_SHA={pre_rx_sha}");
    wait_console_needle(
        orig.as_mut(),
        pre_rx_marker.as_bytes(),
        deadline,
        "pre rx sha",
    );

    // Prepare 64 KiB payload before saving so both the restored VM and the in-flight refusal check
    // can reuse it.
    guest_create_tagged_64k(orig.as_mut(), "/tmp/tx64k", deadline);
    let sync_cmd = "sync && echo \"PRE_SYNC\"\"_OK\"\n";
    write_all_console_input(orig.as_mut(), sync_cmd.as_bytes(), deadline, "pre sync");
    wait_console_needle(orig.as_mut(), b"PRE_SYNC_OK", deadline, "pre sync");

    // Pause quiescent machine and save state + RAM.
    orig.as_mut().pause().expect("pause before save");
    let state = orig.as_ref().save_state().expect("save_state with agent");
    let mut ram = Vec::new();
    orig.as_ref().save_ram(&mut ram).expect("save_ram");

    // Copy the quiescent rootfs snapshot for the restored VM.
    let restored_rootfs_path = tmp_orig.path().join("rootfs-restored.ext4");
    fs::copy(tmp_orig.path().join("rootfs.ext4"), &restored_rootfs_path)
        .expect("copy rootfs for restored vm");

    // Verify save refusal when a TX chain is in flight under backpressure.
    orig.as_mut().resume();
    let copies = backpressure_64k_copies();
    let inflight_cmd = format!(
        "(echo \"INFLIGHT\"\"_START\"; dd if=/dev/zero bs=65536 count={copies} >&3 2>/dev/null; echo \"INFLIGHT\"\"_DONE\") &\n"
    );
    write_all_console_input(
        orig.as_mut(),
        inflight_cmd.as_bytes(),
        deadline,
        "inflight tx",
    );
    wait_console_needle(
        orig.as_mut(),
        b"INFLIGHT_START",
        deadline,
        "inflight tx start",
    );
    thread::sleep(Duration::from_millis(300));
    orig.as_mut().pause().expect("pause with inflight tx");
    let err = orig
        .as_ref()
        .save_state()
        .expect_err("save_state must refuse when agent channel holds an in-flight TX chain");
    assert!(
        matches!(err, Error::SnapshotMalformed(_)),
        "expected SnapshotMalformed for in-flight TX, got {err:?}"
    );
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(sock_orig);

    // Config-mismatch checks on restore.
    let open_restored_block = || {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&restored_rootfs_path)
            .expect("open restored rootfs");
        let b = FileBlockBackend::new(f).expect("FileBlockBackend::new");
        Block::new(Box::new(b) as Box<dyn BlockBackend>, false, 256).expect("Block::new")
    };
    let mismatch_none = X86_64Machine::restore(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: Some(open_restored_block()),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &state,
        &mut Cursor::new(&ram),
    )
    .err()
    .expect("restoring agent-channel snapshot without agent channel must fail");
    assert_eq!(
        mismatch_none,
        Error::SnapshotConfigMismatch {
            field: "agent_channel"
        }
    );

    let mismatch_q = X86_64Machine::restore(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: Some(open_restored_block()),
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig {
                input_queue_size: 32,
            }),
            extra: Default::default(),
        },
        &state,
        &mut Cursor::new(&ram),
    )
    .err()
    .expect("restoring with mismatched input_queue_size must fail");
    assert_eq!(
        mismatch_q,
        Error::SnapshotConfigMismatch {
            field: "agent_channel.input_queue_size"
        }
    );

    // Restore with matching config and exchange bytes in both directions on the fresh socket.
    let prepared = X86_64Machine::restore(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: console_config(),
            root_disk: Some(open_restored_block()),
            output_capacity: 0,
            agent_channel: Some(AgentChannelConfig::default()),
            extra: Default::default(),
        },
        &state,
        &mut Cursor::new(&ram),
    )
    .expect("restore with agent channel");

    let mut fresh_sock = prepared
        .take_agent_channel()
        .expect("restored machine must hand out a fresh agent channel socket");
    let mut restored = MachineGuard::new(prepared.start().expect("start restored"));

    // Post-restore Guest -> Host (fd 3 is still open in raw mode inside guest memory).
    let expected_tx = tagged_64k_pattern();
    let post_tx_cmd = "(cat /tmp/tx64k >&3 && echo \"RESTORED_TX\"\"_OK\") &\n";
    write_all_console_input(
        restored.as_mut(),
        post_tx_cmd.as_bytes(),
        deadline,
        "restored tx",
    );
    let mut got_tx = vec![0u8; expected_tx.len()];
    read_exact_deadline(
        &mut fresh_sock,
        &mut got_tx,
        deadline,
        "restored guest->host",
    );
    assert_bytes_eq(&got_tx, &expected_tx, "restored guest->host");
    wait_console_needle(
        restored.as_mut(),
        b"RESTORED_TX_OK",
        deadline,
        "restored tx ok",
    );

    // Post-restore Host -> Guest.
    let post_rx = host_rx_pattern(65_600);
    let post_rx_sha = sha256_hex(&post_rx);
    let post_rx_cmd = format!(
        "(echo \"RESTORED_RX_SHA=\"$(head -c {} <&3 | busybox sha256sum | head -c 64)) &\n",
        post_rx.len()
    );
    write_all_console_input(
        restored.as_mut(),
        post_rx_cmd.as_bytes(),
        deadline,
        "restored rx",
    );
    write_all_deadline(&mut fresh_sock, &post_rx, deadline, "restored host->guest");
    let post_rx_marker = format!("RESTORED_RX_SHA={post_rx_sha}");
    wait_console_needle(
        restored.as_mut(),
        post_rx_marker.as_bytes(),
        deadline,
        "restored rx sha",
    );
    assert_eq!(restored.stop(), MachineExit::Stopped);

    // Snapshot without an agent channel: header, config section bytes, and restore.
    {
        let elf = minimal_hlt_elf();
        let mut plain = MachineGuard::new(
            X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: console_config(),
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(&elf),
            )
            .expect("start plain machine"),
        );
        thread::sleep(Duration::from_millis(20));
        plain.as_mut().pause().expect("pause plain");
        let plain_state = plain.as_ref().save_state().expect("save plain state");
        let mut plain_ram = Vec::new();
        plain
            .as_ref()
            .save_ram(&mut plain_ram)
            .expect("save plain ram");
        assert_eq!(plain.stop(), MachineExit::Stopped);

        // Verify version and 32-byte canonical config section.
        assert_eq!(&plain_state[0..8], b"RVVMDX64");
        assert_eq!(
            u32::from_le_bytes(plain_state[8..12].try_into().expect("ver")),
            4
        );
        let cfg_len = u32::from_le_bytes(plain_state[44..48].try_into().expect("cfg_len")) as usize;
        let mut expected_cfg = Vec::with_capacity(32);
        expected_cfg.extend_from_slice(&MIN_RAM_BYTES.to_le_bytes());
        expected_cfg.push(1u8);
        expected_cfg.extend_from_slice(&(64u64 * 1024).to_le_bytes());
        expected_cfg.extend_from_slice(&4096u64.to_le_bytes());
        expected_cfg.extend_from_slice(&console::DEFAULT_INPUT_QUEUE_SIZE.to_le_bytes());
        expected_cfg.push(0u8); // has_root_disk = false
        expected_cfg.push(0u8); // has_agent_channel = false
        expected_cfg.push(0u8); // extra_disks = 0
        expected_cfg.push(0u8); // mapped = 0
        expected_cfg.push(0u8); // has_net = false
        assert_eq!(cfg_len, expected_cfg.len());
        assert_eq!(&plain_state[48..48 + cfg_len], expected_cfg.as_slice());

        // Restoring the snapshot without agent channel succeeds and has no agent channel.
        let prep = X86_64Machine::restore(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: console_config(),
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &plain_state,
            &mut Cursor::new(&plain_ram),
        )
        .expect("restore plain");
        assert!(prep.take_agent_channel().is_none());
        let mut restored_plain = MachineGuard::new(prep.start().expect("start restored plain"));
        assert_eq!(restored_plain.stop(), MachineExit::Stopped);
    }
}

// ---------------------------------------------------------------------------
// Test 6b: Extra disks come after the channel, which stays the third device.
// ---------------------------------------------------------------------------

#[test]
fn agent_channel_keeps_its_slot_ahead_of_extra_disks() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux, rootfs)) = locate_fixture() else {
        return;
    };

    // Console, root disk, channel and three disks: six devices, every virtio interrupt line
    // the x86-64 machine has. Each disk has its own size for the guest to report.
    let (tmp, mut machine, sock) = boot_fixture_with_disks(
        &vmlinux,
        &rootfs,
        Some(AgentChannelConfig::default()),
        "extra-disks",
        |dir| {
            (1..=3u64)
                .map(|i| {
                    let file = File::create_new(dir.join(format!("extra-{i}.img")))
                        .expect("create extra disk");
                    file.set_len(i * 1024 * 512).expect("size extra disk");
                    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
                    Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256)
                        .expect("Block::new")
                })
                .collect()
        },
    );
    let mut sock = sock.expect("agent channel socket");
    let deadline = Instant::now() + IO_DEADLINE;

    open_hvc1_raw_fd3(machine.as_mut(), deadline);
    let cmd = "echo \"SLOTS\"\"=$(cat /sys/bus/virtio/devices/virtio2/device)\
        :$(cat /sys/block/vdb/size):$(cat /sys/block/vdc/size):$(cat /sys/block/vdd/size)\" \
        && echo agent-ping >&3\n";
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "slots");
    wait_console_needle(
        machine.as_mut(),
        b"SLOTS=0x0003:1024:2048:3072",
        deadline,
        "the channel is virtio2 and the disks follow",
    );
    let mut ping = [0u8; 11];
    read_exact_deadline(&mut sock, &mut ping, deadline, "guest->host ping");
    assert_bytes_eq(&ping, b"agent-ping\n", "guest->host ping");

    let cmd = "read -r LINE <&3; echo \"GOT\"\"=$LINE\"\n";
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "guest read");
    write_all_deadline(&mut sock, b"host-ping\n", deadline, "host->guest ping");
    wait_console_needle(
        machine.as_mut(),
        b"GOT=host-ping",
        deadline,
        "host->guest ping",
    );

    // The last disk is the sixth device, on the last interrupt line.
    let cmd = "echo last-$((6*7)) | dd of=/dev/vdd bs=512 seek=3 2>/dev/null; sync; \
        echo \"VDD\"\"=$?\"\n";
    write_all_console_input(machine.as_mut(), cmd.as_bytes(), deadline, "write vdd");
    wait_console_needle(machine.as_mut(), b"VDD=0", deadline, "write vdd");
    assert_eq!(machine.stop(), MachineExit::Stopped);

    let image = fs::read(tmp.path().join("extra-3.img")).expect("read the last disk");
    assert_bytes_eq(
        &image[3 * 512..3 * 512 + 8],
        b"last-42\n",
        "sector 3 of the last disk",
    );
}

// ---------------------------------------------------------------------------
// Test 7: Unit test of AgentChannel against hand-built virtqueues.
// ---------------------------------------------------------------------------

struct DummyIrq(AtomicUsize);

impl Interrupt for DummyIrq {
    fn signal_used_queue(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
    fn signal_config_change(&self) {}
}

fn make_test_mem() -> GuestMemory {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let reg = host.alloc_backing(256 * 1024).expect("alloc_backing");
    let ram = GuestRam::map(&registry, reg.id).expect("GuestRam::map");
    let _ = host.release_region(reg.id);
    GuestMemory::new(vec![(GuestAddress(0x1000_0000), Arc::new(ram))]).expect("GuestMemory::new")
}

fn mmio_write_u32(t: &mut MmioTransport, offset: u64, val: u32, mem: &GuestMemory, irq: &DummyIrq) {
    t.write(offset, &val.to_le_bytes(), mem, irq);
}

fn mmio_read_u32(t: &mut MmioTransport, offset: u64) -> u32 {
    let mut b = [0u8; 4];
    t.read(offset, &mut b);
    u32::from_le_bytes(b)
}

fn setup_agent_transport(mem: &GuestMemory, irq: &DummyIrq) -> (MmioTransport, UnixStream) {
    const RAM_BASE: u64 = 0x1000_0000;
    let (dev, peer) = AgentChannel::pair(16).expect("AgentChannel::pair");
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, mem, irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        mem,
        irq,
    );
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, mem, irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1, mem, irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        mem,
        irq,
    );
    for (q_idx, desc, avail, used) in [
        (
            RX_QUEUE as u32,
            RAM_BASE + 0x1000,
            RAM_BASE + 0x2000,
            RAM_BASE + 0x3000,
        ),
        (
            TX_QUEUE as u32,
            RAM_BASE + 0x4000,
            RAM_BASE + 0x5000,
            RAM_BASE + 0x6000,
        ),
    ] {
        mmio_write_u32(&mut t, REG_QUEUE_SEL, q_idx, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_NUM, 16, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, mem, irq);
        mmio_write_u32(
            &mut t,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            mem,
            irq,
        );
        mmio_write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32, mem, irq);
        mmio_write_u32(&mut t, REG_QUEUE_READY, 1, mem, irq);
    }
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        mem,
        irq,
    );
    assert!(t.is_active());
    (t, peer)
}

fn write_desc(mem: &GuestMemory, table: u64, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    raw[14..16].copy_from_slice(&next.to_le_bytes());
    mem.write(GuestAddress(table + u64::from(idx) * 16), &raw)
        .expect("write desc");
}

fn push_avail(mem: &GuestMemory, avail: u64, q_size: u16, head: u16, next_avail: &mut u16) {
    let slot = *next_avail % q_size;
    mem.write(
        GuestAddress(avail + 4 + u64::from(slot) * 2),
        &head.to_le_bytes(),
    )
    .expect("write avail ring");
    *next_avail = next_avail.wrapping_add(1);
    mem.write(GuestAddress(avail + 2), &next_avail.to_le_bytes())
        .expect("write avail idx");
}

fn read_used_idx(mem: &GuestMemory, used: u64) -> u16 {
    let mut b = [0u8; 2];
    mem.read(GuestAddress(used + 2), &mut b)
        .expect("read used idx");
    u16::from_le_bytes(b)
}

#[test]
fn agent_channel_virtqueue_unit_edge_cases() {
    const RAM_BASE: u64 = 0x1000_0000;
    const RX_DESC: u64 = RAM_BASE + 0x1000;
    const RX_AVAIL: u64 = RAM_BASE + 0x2000;
    const RX_USED: u64 = RAM_BASE + 0x3000;
    const TX_DESC: u64 = RAM_BASE + 0x4000;
    const TX_AVAIL: u64 = RAM_BASE + 0x5000;
    const TX_USED: u64 = RAM_BASE + 0x6000;
    const DATA_BUF: u64 = RAM_BASE + 0x1_0000;

    // 1. Writable descriptor on TX queue (should be readable) faults the device.
    {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, mut peer) = setup_agent_transport(&mem, &irq);
        let mut tx_avail = 0u16;
        write_desc(&mem, TX_DESC, 0, DATA_BUF, 16, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, TX_AVAIL, 16, 0, &mut tx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);

        assert!(!t.is_active());
        assert_ne!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );
        peer.set_nonblocking(true).expect("nonblocking");
        let mut b = [0u8; 8];
        assert_eq!(
            peer.read(&mut b).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    // 2. Readable descriptor on RX queue (should be writable) faults the device.
    {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, mut peer) = setup_agent_transport(&mem, &irq);
        peer.write_all(b"hello").expect("peer write");
        let mut rx_avail = 0u16;
        write_desc(&mem, RX_DESC, 0, DATA_BUF, 16, 0, 0);
        push_avail(&mem, RX_AVAIL, 16, 0, &mut rx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);

        assert!(!t.is_active());
        assert_ne!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );
    }

    // 3. Zero-length buffers on TX and RX fault cleanly without panicking.
    for is_tx in [true, false] {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, mut peer) = setup_agent_transport(&mem, &irq);
        if !is_tx {
            peer.write_all(b"x").expect("peer write");
        }
        let mut avail = 0u16;
        if is_tx {
            write_desc(&mem, TX_DESC, 0, DATA_BUF, 0, 0, 0);
            push_avail(&mem, TX_AVAIL, 16, 0, &mut avail);
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
        } else {
            write_desc(&mem, RX_DESC, 0, DATA_BUF, 0, VIRTQ_DESC_F_WRITE, 0);
            push_avail(&mem, RX_AVAIL, 16, 0, &mut avail);
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);
        }
        assert!(!t.is_active());
        assert_ne!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );
    }

    // 4. Peer closed while idle and while a TX chain is stalled under backpressure.
    {
        let mem = make_test_mem();
        let irq = DummyIrq(AtomicUsize::new(0));
        let (mut t, peer) = setup_agent_transport(&mem, &irq);

        // Fill the socket until TX stalls with a pending chain.
        let payload = vec![0x5au8; 4096];
        mem.write(GuestAddress(DATA_BUF), &payload)
            .expect("write payload");
        let max_chunks = (probe_unix_socket_capacity() / 4096) * 4 + 64;
        let mut tx_avail = 0u16;
        let mut stalled = false;
        for _ in 0..max_chunks {
            let used_before = read_used_idx(&mem, TX_USED);
            write_desc(&mem, TX_DESC, 0, DATA_BUF, 4096, 0, 0);
            push_avail(&mem, TX_AVAIL, 16, 0, &mut tx_avail);
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
            if read_used_idx(&mem, TX_USED) == used_before {
                stalled = true;
                break;
            }
        }
        assert!(stalled, "TX must stall when peer does not read");
        assert!(read_used_idx(&mem, TX_USED) < tx_avail);

        // Close the peer while the TX chain is stalled; host_event must complete and discard it.
        drop(peer);
        let _ = t.host_event(&mem, &irq);
        assert_eq!(read_used_idx(&mem, TX_USED), tx_avail);
        assert!(t.is_active());
        assert_eq!(
            mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
            0
        );

        // Subsequent TX after peer close completes immediately without stalling or faulting.
        write_desc(&mem, TX_DESC, 0, DATA_BUF, 64, 0, 0);
        push_avail(&mem, TX_AVAIL, 16, 0, &mut tx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
        assert_eq!(read_used_idx(&mem, TX_USED), tx_avail);
        assert!(t.is_active());

        // Posting an RX buffer after peer close observes EOF without faulting or consuming buffer.
        let mut rx_avail = 0u16;
        write_desc(&mem, RX_DESC, 0, DATA_BUF, 64, VIRTQ_DESC_F_WRITE, 0);
        push_avail(&mem, RX_AVAIL, 16, 0, &mut rx_avail);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);
        assert_eq!(read_used_idx(&mem, RX_USED), 0);
        assert!(t.is_active());
    }
}
