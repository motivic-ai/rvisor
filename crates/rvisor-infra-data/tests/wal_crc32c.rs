#![forbid(unsafe_code)]

//! The WAL record checksum is CRC32C whichever code computes it: a file framed here with a
//! bit-at-a-time CRC32C replays through `LocalWalDataLog`, and a file `LocalWalDataLog` wrote
//! verifies under the same bit-at-a-time function. With `crc-bench`, a WAL written under one
//! `RVISOR_DATA_CRC32C` implementation replays under the other, each in its own child process.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_data::log::{DATA_WAL_MAGIC, DATA_WAL_VERSION};
use rvisor_infra_data::{DataLog, DurabilityMode, LocalWalDataLog};

const FILE_HEADER_LEN: usize = 12;
const RECORD_HEADER_LEN: usize = 25;
const KIND_ENTRY: u8 = 1;
const LENGTHS: [usize; 13] = [
    1, 7, 8, 9, 63, 64, 65, 255, 4096, 8191, 24_576, 24_581, 70_001,
];

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rvisor-data-wal-crc32c-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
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

fn crc32c_bitwise(initial: u32, data: &[u8]) -> u32 {
    let mut crc = !initial;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn payloads() -> Vec<Vec<u8>> {
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    LENGTHS
        .iter()
        .map(|&len| {
            (0..len)
                .map(|_| {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    s as u8
                })
                .collect()
        })
        .collect()
}

fn record_header(index: u64, term: u64, payload: &[u8]) -> [u8; RECORD_HEADER_LEN] {
    let mut hdr = [0u8; RECORD_HEADER_LEN];
    hdr[0] = KIND_ENTRY;
    hdr[1..9].copy_from_slice(&index.to_le_bytes());
    hdr[9..17].copy_from_slice(&term.to_le_bytes());
    hdr[17..21].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    let crc = crc32c_bitwise(crc32c_bitwise(0, &hdr[..21]), payload);
    hdr[21..25].copy_from_slice(&crc.to_le_bytes());
    hdr
}

#[test]
fn wal_framed_with_bitwise_crc32c_replays() {
    let dir = TempDir::new();
    let payloads = payloads();
    let mut wal = vec![0u8; FILE_HEADER_LEN];
    wal[0..4].copy_from_slice(&DATA_WAL_MAGIC);
    wal[4..6].copy_from_slice(&DATA_WAL_VERSION.to_le_bytes());
    for (i, payload) in payloads.iter().enumerate() {
        wal.extend_from_slice(&record_header(i as u64 + 1, 1, payload));
        wal.extend_from_slice(payload);
    }
    let wal_path = dir.0.join("data.wal");
    fs::write(&wal_path, &wal).expect("write wal");

    let log = LocalWalDataLog::open(&dir.0, DurabilityMode::WalBuffered).expect("open wal");
    let entries = log.replay_from(1).expect("replay");
    let replayed: Vec<(u64, &[u8])> = entries
        .iter()
        .map(|e| (e.index, e.payload.as_slice()))
        .collect();
    let expected: Vec<(u64, &[u8])> = payloads
        .iter()
        .enumerate()
        .map(|(i, p)| (i as u64 + 1, p.as_slice()))
        .collect();
    assert_eq!(replayed, expected);
    assert_eq!(
        fs::metadata(&wal_path).expect("stat wal").len(),
        wal.len() as u64
    );
}

#[test]
fn wal_written_by_the_log_verifies_under_bitwise_crc32c() {
    let dir = TempDir::new();
    let payloads = payloads();
    let log = LocalWalDataLog::open(&dir.0, DurabilityMode::WalBuffered).expect("open wal");
    for payload in &payloads {
        log.append(payload).expect("append");
    }
    drop(log);

    let wal = fs::read(dir.0.join("data.wal")).expect("read wal");
    let mut rest = &wal[FILE_HEADER_LEN..];
    for (i, payload) in payloads.iter().enumerate() {
        let (hdr, tail) = rest.split_at(RECORD_HEADER_LEN);
        let term = u64::from_le_bytes(hdr[9..17].try_into().unwrap());
        assert_eq!(
            hdr,
            record_header(i as u64 + 1, term, payload),
            "record {i}"
        );
        let (body, tail) = tail.split_at(payload.len());
        assert_eq!(body, payload.as_slice(), "record {i}");
        rest = tail;
    }
    assert!(rest.is_empty());
}

#[cfg(feature = "crc-bench")]
mod across_implementations {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    use rvisor_infra_data::util::crc32c_impl;

    const DIR_VAR: &str = "RVISOR_DATA_CRC32C_TEST_DIR";

    fn run_child(test: &str, crc_impl: &str, dir: &Path) {
        let status = Command::new(std::env::current_exe().expect("current exe"))
            .args([test, "--exact", "--include-ignored", "--test-threads=1"])
            .env("RVISOR_DATA_CRC32C", crc_impl)
            .env(DIR_VAR, dir)
            .status()
            .expect("run child");
        assert!(status.success(), "{test} under {crc_impl}: {status}");
        let marker = dir.join(format!("{test}.done"));
        assert!(marker.is_file(), "{test} did not run under {crc_impl}");
        fs::remove_file(marker).expect("remove marker");
    }

    fn child_dir() -> Option<PathBuf> {
        let dir = PathBuf::from(std::env::var_os(DIR_VAR)?);
        let want = std::env::var("RVISOR_DATA_CRC32C").expect("implementation");
        assert_eq!(crc32c_impl(), want);
        Some(dir)
    }

    #[test]
    #[ignore = "child of wal_written_under_one_implementation_replays_under_the_other"]
    fn child_write() {
        let Some(dir) = child_dir() else { return };
        let log = LocalWalDataLog::open(&dir, DurabilityMode::WalBuffered).expect("open wal");
        for payload in payloads() {
            log.append(&payload).expect("append");
        }
        drop(log);
        fs::write(dir.join("across_implementations::child_write.done"), b"").expect("marker");
    }

    #[test]
    #[ignore = "child of wal_written_under_one_implementation_replays_under_the_other"]
    fn child_replay() {
        let Some(dir) = child_dir() else { return };
        let log = LocalWalDataLog::open(&dir, DurabilityMode::WalBuffered).expect("open wal");
        let entries = log.replay_from(1).expect("replay");
        let replayed: Vec<Vec<u8>> = entries.into_iter().map(|e| e.payload).collect();
        assert_eq!(replayed, payloads());
        fs::write(dir.join("across_implementations::child_replay.done"), b"").expect("marker");
    }

    #[test]
    fn wal_written_under_one_implementation_replays_under_the_other() {
        for (writer, reader) in [
            ("slice-by-16", "crc32c-crate"),
            ("crc32c-crate", "slice-by-16"),
        ] {
            let dir = TempDir::new();
            run_child("across_implementations::child_write", writer, &dir.0);
            run_child("across_implementations::child_replay", reader, &dir.0);
        }
    }
}
