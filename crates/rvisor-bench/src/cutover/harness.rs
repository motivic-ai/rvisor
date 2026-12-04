use std::env;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

const STATE_MAGIC: [u8; 4] = *b"RVCU";
const STATE_VERSION: u16 = 1;
pub(super) const STATE_HEADER_LEN: usize = 26;
pub(super) const STATE_ENTRY_LEN: usize = 64;

pub(super) const CTRL_READY: u8 = b'R';
pub(super) const CTRL_PREPARED: u8 = b'P';
pub(super) const CTRL_GO: u8 = b'G';
pub(super) const CTRL_ACK: u8 = b'K';

const IO_TIMEOUT: Duration = Duration::from_secs(15);

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// RAII isolation helpers (fresh temp dirs + child cleanup)
// ============================================================================

pub(super) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(super) fn new(prefix: &str) -> Result<Self, String> {
        let pid = std::process::id();
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create temp dir {}: {e}", path.display()))?;
        Ok(Self { path })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(super) struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub(super) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub(super) fn wait_success(&mut self, label: &str) -> Result<(), String> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let status = child
            .wait()
            .map_err(|e| format!("failed to wait for {label}: {e}"))?;
        if !status.success() {
            return Err(format!("{label} exited with status {status}"));
        }
        Ok(())
    }

    pub(super) fn wait_status(&mut self, label: &str) -> Result<ExitStatus, String> {
        let Some(mut child) = self.child.take() else {
            return Err(format!("{label} already waited"));
        };
        child
            .wait()
            .map_err(|e| format!("failed to wait for {label}: {e}"))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ============================================================================
// Serialized Worker State Envelope (identical wire format for both mechanisms)
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SandboxEntry {
    shard: u16,
    sequence: u64,
    warden_pid: u32,
    state: u8,
    pub(super) expected_ping: u8,
    pub(super) expected_pong: u8,
    epoch_token: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WorkerStateEnvelope {
    worker_epoch: u64,
    pub(super) entries: Vec<SandboxEntry>,
}

impl WorkerStateEnvelope {
    pub(super) fn build(worker_epoch: u64, num_fds: usize) -> Self {
        let mut entries = Vec::with_capacity(num_fds);
        for i in 0..num_fds {
            entries.push(SandboxEntry {
                shard: (i % 16) as u16,
                sequence: 1000 + i as u64,
                warden_pid: 40_000 + i as u32,
                state: 1, // Running
                expected_ping: post_ping_byte(i),
                expected_pong: post_pong_byte(i),
                epoch_token: worker_epoch.wrapping_mul(31).wrapping_add(i as u64),
            });
        }
        Self {
            worker_epoch,
            entries,
        }
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let body_len = self.entries.len() * STATE_ENTRY_LEN;
        let mut out = Vec::with_capacity(STATE_HEADER_LEN + body_len);
        out.extend_from_slice(&STATE_MAGIC);
        out.extend_from_slice(&STATE_VERSION.to_le_bytes());
        out.extend_from_slice(&self.worker_epoch.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        let checksum_off = out.len();
        out.extend_from_slice(&0u64.to_le_bytes());

        for e in &self.entries {
            let start = out.len();
            out.extend_from_slice(&e.shard.to_le_bytes());
            out.extend_from_slice(&e.sequence.to_le_bytes());
            out.extend_from_slice(&e.warden_pid.to_le_bytes());
            out.push(e.state);
            out.push(e.expected_ping);
            out.push(e.expected_pong);
            out.push(0u8); // pad
            out.extend_from_slice(&e.epoch_token.to_le_bytes());
            // Deterministic metadata padding (control path hint / cgroup / lease metadata)
            while out.len() - start < STATE_ENTRY_LEN {
                out.push(((e.sequence as usize + out.len()) & 0xFF) as u8);
            }
        }

        let checksum = fnv1a64(&out[STATE_HEADER_LEN..]);
        out[checksum_off..checksum_off + 8].copy_from_slice(&checksum.to_le_bytes());
        out
    }

    pub(super) fn decode(buf: &[u8]) -> Result<Self, String> {
        if buf.len() < STATE_HEADER_LEN {
            return Err(format!("state envelope truncated: {} bytes", buf.len()));
        }
        if buf[0..4] != STATE_MAGIC {
            return Err("invalid state envelope magic".into());
        }
        let version = u16::from_le_bytes([buf[4], buf[5]]);
        if version != STATE_VERSION {
            return Err(format!("unsupported state envelope version {version}"));
        }
        let worker_epoch = u64::from_le_bytes(buf[6..14].try_into().unwrap());
        let count = u32::from_le_bytes(buf[14..18].try_into().unwrap()) as usize;
        let expected_checksum = u64::from_le_bytes(buf[18..26].try_into().unwrap());
        let expected_len = STATE_HEADER_LEN
            .checked_add(
                count
                    .checked_mul(STATE_ENTRY_LEN)
                    .ok_or("entry len overflow")?,
            )
            .ok_or("envelope len overflow")?;
        if buf.len() != expected_len {
            return Err(format!(
                "state envelope length mismatch: got {}, expected {expected_len}",
                buf.len()
            ));
        }
        let actual_checksum = fnv1a64(&buf[STATE_HEADER_LEN..]);
        if actual_checksum != expected_checksum {
            return Err("state envelope checksum mismatch".into());
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let base = STATE_HEADER_LEN + i * STATE_ENTRY_LEN;
            let shard = u16::from_le_bytes([buf[base], buf[base + 1]]);
            let sequence = u64::from_le_bytes(buf[base + 2..base + 10].try_into().unwrap());
            let warden_pid = u32::from_le_bytes(buf[base + 10..base + 14].try_into().unwrap());
            let state = buf[base + 14];
            let expected_ping = buf[base + 15];
            let expected_pong = buf[base + 16];
            let epoch_token = u64::from_le_bytes(buf[base + 18..base + 26].try_into().unwrap());
            entries.push(SandboxEntry {
                shard,
                sequence,
                warden_pid,
                state,
                expected_ping,
                expected_pong,
                epoch_token,
            });
        }
        Ok(Self {
            worker_epoch,
            entries,
        })
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

pub(super) fn pre_ping_byte(idx: usize) -> u8 {
    0xA0 | ((idx as u8) & 0x0F)
}

pub(super) fn post_ping_byte(idx: usize) -> u8 {
    0x50 | ((idx as u8) & 0x0F)
}

pub(super) fn post_pong_byte(idx: usize) -> u8 {
    0x60 | ((idx as u8) & 0x0F)
}

pub(super) fn inflight_pattern(idx: usize, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    for b in 0..len {
        out.push(
            ((idx
                .wrapping_mul(37)
                .wrapping_add(b.wrapping_mul(13))
                .wrapping_add(0xC3))
                & 0xFF) as u8,
        );
    }
    out
}

pub(super) fn set_timeouts(sock: &UnixStream) -> Result<(), String> {
    sock.set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    sock.set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| format!("set_write_timeout failed: {e}"))?;
    Ok(())
}

pub(super) fn resolve_helper_bin(cfg_bin: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = cfg_bin {
        return Ok(p.to_path_buf());
    }
    env::current_exe().map_err(|e| format!("failed to resolve current_exe: {e}"))
}

pub(super) fn host_label() -> String {
    let cpus = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    format!("{}/{} ({cpus} CPUs)", env::consts::OS, env::consts::ARCH)
}
