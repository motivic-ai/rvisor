use rvisor_protocol::{Attempt, ExitReason, JobId, PlacementEpoch, RECORD_VERSION};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_record(code: i32) -> ExitRecord {
    ExitRecord {
        record_version: RECORD_VERSION,
        job_id: JobId::new(2, 42),
        reason: ExitReason::Exited,
        worker_id: 9,
        epoch: PlacementEpoch(3),
        attempt: Attempt(1),
        exit_code: code,
        exited_at_unix_ms: 1_800_000_000_000,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    }
}

#[test]
fn atomic_write_read_roundtrip_leaves_no_temp_files() {
    let tmp = TempDir::new("rvisor-ctrl-journal-unit");
    let path = tmp.0.join("exit.journal");
    let journal = ExitJournal::new(&path);

    assert_eq!(journal.try_read().unwrap(), None);

    let rec = sample_record(0);
    journal.write(&rec).unwrap();

    let entries: Vec<_> = fs::read_dir(&tmp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![OsString::from("exit.journal")]);

    assert_eq!(journal.read().unwrap(), rec);
    assert_eq!(journal.try_read().unwrap(), Some(rec));

    // Overwriting atomically replaces the file and still leaves no temp files.
    let rec2 = sample_record(137);
    journal.write(&rec2).unwrap();
    let entries2: Vec<_> = fs::read_dir(&tmp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries2, vec![OsString::from("exit.journal")]);
    assert_eq!(journal.read().unwrap(), rec2);
}

#[test]
fn rejects_invalid_record_without_creating_files() {
    let tmp = TempDir::new("rvisor-ctrl-journal-badrec");
    let path = tmp.0.join("exit.journal");
    let mut bad = sample_record(0);
    bad.record_version = 999;

    let err = ExitJournal::write_atomic(&path, &bad).unwrap_err();
    assert!(matches!(
        err,
        ControlError::Wire(WireError::UnsupportedVersion(999))
    ));
    assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 0);
}

#[test]
fn rejects_truncated_and_trailing_bytes() {
    let tmp = TempDir::new("rvisor-ctrl-journal-corrupt");
    let short_path = tmp.0.join("short.journal");
    fs::write(&short_path, [0u8; 10]).unwrap();
    assert!(matches!(
        ExitJournal::read_file(&short_path),
        Err(ControlError::Wire(WireError::BufferTooShort { .. }))
    ));

    let long_path = tmp.0.join("long.journal");
    let mut bytes = sample_record(0).encode().unwrap().to_vec();
    bytes.push(0);
    fs::write(&long_path, bytes).unwrap();
    assert!(matches!(
        ExitJournal::read_file(&long_path),
        Err(ControlError::Wire(WireError::TrailingBytes(1)))
    ));

    let v1_path = tmp.0.join("v1.journal");
    let mut v1_bytes = sample_record(0).encode().unwrap();
    v1_bytes[0..2].copy_from_slice(&1u16.to_le_bytes());
    fs::write(&v1_path, v1_bytes).unwrap();
    assert!(matches!(
        ExitJournal::read_file(&v1_path),
        Err(ControlError::Wire(WireError::UnsupportedVersion(1)))
    ));
}

#[test]
fn failed_rename_cleans_up_temp_file() {
    let tmp = TempDir::new("rvisor-ctrl-journal-rename-fail");
    let dir_target = tmp.0.join("existing-dir");
    fs::create_dir(&dir_target).unwrap();

    let err = ExitJournal::write_atomic(&dir_target, &sample_record(0)).unwrap_err();
    assert!(matches!(err, ControlError::Io(_)));

    let entries: Vec<_> = fs::read_dir(&tmp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![OsString::from("existing-dir")]);
}
