use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::Kvm;
use rvisor_vivid::EM_X86_64;
use rvisor_vivid::agent_channel::AgentChannelConfig;
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
};
use tempfile::TempDir;

pub(crate) const BOOT_DEADLINE: Duration = Duration::from_secs(60);
pub(crate) const IO_DEADLINE: Duration = Duration::from_secs(45);
pub(crate) const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;

// Base64 of all 256 byte values 0x00..=0xff in ascending order.
pub(crate) const ALL_256_BYTES_B64: &str = "\
AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4v\
MDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5f\
YGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6P\
kJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/\
wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v\
8PHy8/T19vf4+fr7/P3+/w==";

pub(crate) fn temp_dir(tag: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vivid-agent-ch-{tag}-"))
        .tempdir()
        .expect("create temp dir")
}

pub(crate) struct MachineGuard(Option<X86_64Machine>);

impl MachineGuard {
    pub(crate) fn new(machine: X86_64Machine) -> Self {
        Self(Some(machine))
    }

    pub(crate) fn as_ref(&self) -> &X86_64Machine {
        self.0.as_ref().expect("machine present")
    }

    pub(crate) fn as_mut(&mut self) -> &mut X86_64Machine {
        self.0.as_mut().expect("machine present")
    }

    pub(crate) fn stop(&mut self) -> MachineExit {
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

pub(crate) struct ChildGuard(pub(crate) Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub(crate) fn kvm_available() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid agent channel test: /dev/kvm is not available on this host");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

pub(crate) fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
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

pub(crate) fn copy_rootfs(fixture_rootfs: &Path, tag: &str) -> (TempDir, File) {
    let dir = temp_dir(tag);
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
pub(crate) fn probe_unix_socket_capacity() -> usize {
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

pub(crate) fn assert_bytes_eq(got: &[u8], expected: &[u8], ctx: &str) {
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

pub(crate) fn output_tail(bytes: &[u8]) -> String {
    const MAX_TAIL: usize = 4096;
    let start = bytes.len().saturating_sub(MAX_TAIL);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

pub(crate) fn write_all_console_input(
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

pub(crate) fn wait_console_after(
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

pub(crate) fn wait_console_needle(
    machine: &mut X86_64Machine,
    needle: &[u8],
    deadline: Instant,
    ctx: &str,
) {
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

pub(crate) fn console_config() -> ConsoleConfig {
    ConsoleConfig {
        output_capacity: 64 * 1024,
        input_capacity: 4096,
        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
    }
}

pub(crate) fn boot_fixture(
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
pub(crate) fn boot_fixture_with_disks(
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
pub(crate) fn open_hvc1_raw_fd3(machine: &mut X86_64Machine, deadline: Instant) {
    let cmd = "exec 3<>/dev/hvc1 && stty raw -echo <&3 && echo \"HVC1\"\"_RAW_OK\"\n";
    write_all_console_input(machine, cmd.as_bytes(), deadline, "open hvc1 raw fd3");
    wait_console_needle(machine, b"HVC1_RAW_OK", deadline, "open hvc1 raw fd3");
}

pub(crate) fn read_exact_deadline(
    sock: &mut UnixStream,
    mut buf: &mut [u8],
    deadline: Instant,
    ctx: &str,
) {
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

pub(crate) fn write_all_deadline(
    sock: &mut UnixStream,
    mut buf: &[u8],
    deadline: Instant,
    ctx: &str,
) {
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
pub(crate) fn sha256_hex(data: &[u8]) -> String {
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
pub(crate) fn tagged_64k_pattern() -> Vec<u8> {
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

pub(crate) fn repeat_tagged_64k(copies: usize) -> Vec<u8> {
    let block = tagged_64k_pattern();
    let mut out = Vec::with_capacity(block.len() * copies);
    for _ in 0..copies {
        out.extend_from_slice(&block);
    }
    out
}

/// Has the guest create `path` matching [`tagged_64k_pattern`] using BusyBox `base64`.
pub(crate) fn guest_create_tagged_64k(machine: &mut X86_64Machine, path: &str, deadline: Instant) {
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
pub(crate) fn host_rx_pattern(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let block = (i / 256) as u8;
        let offset = (i % 256) as u8;
        out.push(offset ^ block.wrapping_mul(37).wrapping_add(13));
    }
    out
}

/// Number of 65,600-byte blocks needed to exceed `probe_unix_socket_capacity()` comfortably.
pub(crate) fn backpressure_64k_copies() -> usize {
    let cap = probe_unix_socket_capacity();
    let target = (cap.saturating_mul(2)).max(1024 * 1024);
    let block_len = 16 * (4 + 4096);
    target.div_ceil(block_len).max(16)
}

/// Builds a minimal x86-64 ELF that immediately executes `hlt` on vCPU 0.
pub(crate) fn minimal_hlt_elf() -> Vec<u8> {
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
