//! Musl-static guest fixture for shared-volume integration tests (`volume_mount.rs`).
//!
//! Built by `cargo xtask fixtures` (`volume-io`) for both musl targets.
//! Subcommands (passed as `argv[1]`):
//! - `write-pattern <dir> <name> <len>`
//! - `verify-pattern <dir> <name> <len>`
//! - `check-ro <existing-file> <new-file>`
//! - `rename-unlink <dir> <old> <new> <drop>`
//! - `verify-rename-unlink <dir> <old> <new> <drop> <len>`
//! - `append-writer <file> <writer-id> <count> <delay-ms> [lockfile] [--done <path>]`
//! - `poll-reader <file> <done-file> <min-polls>`
//! - `verify-records <file> <writers-csv> <count-per-writer>`
//! - `write-unclosed-wait <file>`
//! - `pager-restart-io <dir> <file1> <len1> <file2> <len2>`
//! - `stop-resume <dir> <file1> <len1> <file2> <len2>`
//! - `hold-and-release <file|dir|cwd|lock|symlink> <dir>`
//! - `ready-sleep`

use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::process;
use std::thread;
use std::time::{Duration, Instant};

const RECORD_LEN: usize = 64;
const EAGAIN: i32 = 11;
const EROFS: i32 = 30;
const RETRY_LIMIT: Duration = Duration::from_secs(20);

fn pattern_bytes(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect()
}

fn is_retryable(err: &io::Error) -> bool {
    err.kind() == ErrorKind::WouldBlock || err.raw_os_error() == Some(EAGAIN)
}

fn retry_eagain<T, F>(label: &str, mut op: F) -> T
where
    F: FnMut() -> io::Result<T>,
{
    let deadline = Instant::now() + RETRY_LIMIT;
    loop {
        match op() {
            Ok(v) => return v,
            Err(e) if is_retryable(&e) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => fail(&format!("{label}: {e} (raw={:?})", e.raw_os_error())),
        }
    }
}

fn fail(msg: &str) -> ! {
    let _ = writeln!(io::stderr(), "volume-io: {msg}");
    process::exit(1);
}

fn format_record(writer_id: u32, seq: u32) -> [u8; RECORD_LEN] {
    let prefix = format!("W{writer_id:02}:{seq:05}:");
    let checksum = (writer_id.wrapping_mul(131) ^ seq.wrapping_mul(977)) & 0xFFFF;
    let suffix = format!(":{checksum:04x}\n");
    let pad_len = RECORD_LEN - prefix.len() - suffix.len();
    let pad_ch = (b'a' + ((writer_id + seq) % 26) as u8) as char;
    let mut line = String::with_capacity(RECORD_LEN);
    line.push_str(&prefix);
    for _ in 0..pad_len {
        line.push(pad_ch);
    }
    line.push_str(&suffix);
    assert_eq!(line.len(), RECORD_LEN);
    let mut out = [0u8; RECORD_LEN];
    out.copy_from_slice(line.as_bytes());
    out
}

fn parse_record(chunk: &[u8]) -> Result<(u32, u32), String> {
    if chunk.len() != RECORD_LEN {
        return Err(format!("short record: {} bytes", chunk.len()));
    }
    let s = std::str::from_utf8(chunk).map_err(|_| "non-utf8 record".to_owned())?;
    if !s.starts_with('W') || !s.ends_with('\n') {
        return Err(format!("bad framing: {s:?}"));
    }
    let trimmed = &s[1..s.len() - 1];
    let mut parts = trimmed.split(':');
    let wid: u32 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| format!("bad writer id in {s:?}"))?;
    let seq: u32 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| format!("bad seq in {s:?}"))?;
    let expected = format_record(wid, seq);
    if chunk != expected {
        return Err(format!("record mismatch for W{wid:02}:{seq:05}: {s:?}"));
    }
    Ok((wid, seq))
}

fn cmd_write_pattern(args: &[String]) {
    if args.len() != 3 {
        fail("usage: write-pattern <dir> <name> <len>");
    }
    let dir = Path::new(&args[0]);
    let file_path = dir.join(&args[1]);
    let len: usize = args[2].parse().unwrap_or_else(|_| fail("bad len"));
    retry_eagain("create_dir_all", || fs::create_dir_all(dir));
    let data = pattern_bytes(len);
    let mut file = retry_eagain("create pattern file", || File::create(&file_path));
    file.write_all(&data)
        .unwrap_or_else(|e| fail(&format!("write pattern: {e}")));
    drop(file);
}

fn cmd_verify_pattern(args: &[String]) {
    if args.len() != 3 {
        fail("usage: verify-pattern <dir> <name> <len>");
    }
    let dir = Path::new(&args[0]);
    let name = &args[1];
    let file_path = dir.join(name);
    let len: usize = args[2].parse().unwrap_or_else(|_| fail("bad len"));

    let meta = retry_eagain("stat pattern file", || fs::metadata(&file_path));
    if meta.len() as usize != len {
        fail(&format!("stat size {} != expected {len}", meta.len()));
    }

    let entries = retry_eagain("readdir", || {
        fs::read_dir(dir)?
            .map(|r| r.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()
    });
    if !entries.iter().any(|e| e == name) {
        fail(&format!("readdir missing {name:?}; entries={entries:?}"));
    }

    let actual = retry_eagain("read pattern file", || fs::read(&file_path));
    let expected = pattern_bytes(len);
    if actual != expected {
        fail(&format!(
            "pattern content mismatch (actual {} bytes, expected {} bytes)",
            actual.len(),
            expected.len()
        ));
    }
}

fn cmd_check_ro(args: &[String]) {
    if args.len() != 2 {
        fail("usage: check-ro <existing-file> <new-file>");
    }
    let existing = Path::new(&args[0]);
    let new_file = Path::new(&args[1]);

    let bytes = retry_eagain("read ro file", || fs::read(existing));
    if bytes.is_empty() {
        fail("expected non-empty ro file");
    }

    match OpenOptions::new().write(true).open(existing) {
        Ok(_) => fail("writable open on read-only mount unexpectedly succeeded"),
        Err(e) if e.raw_os_error() == Some(EROFS) => {}
        Err(e) => fail(&format!("expected EROFS on write open, got {e}")),
    }

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(new_file)
    {
        Ok(_) => fail("create on read-only mount unexpectedly succeeded"),
        Err(e) if e.raw_os_error() == Some(EROFS) => {}
        Err(e) => fail(&format!("expected EROFS on create, got {e}")),
    }
}

fn cmd_unlink_file(args: &[String]) {
    if args.len() != 1 {
        fail("usage: unlink-file <path>");
    }
    retry_eagain("unlink", || fs::remove_file(&args[0]));
}

fn cmd_verify_absent(args: &[String]) {
    if args.len() != 4 {
        fail("usage: verify-absent <dir> <absent> <present> <len>");
    }
    let dir = Path::new(&args[0]);
    let absent = &args[1];
    let present = &args[2];
    let len: usize = args[3].parse().unwrap_or_else(|_| fail("bad len"));

    match fs::metadata(dir.join(absent)) {
        Ok(_) => fail(&format!("expected {absent:?} to be absent")),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => fail(&format!("stat {absent:?}: {e}")),
    }

    let entries = retry_eagain("readdir after unlink", || {
        fs::read_dir(dir)?
            .map(|r| r.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()
    });
    if !entries.iter().any(|e| e == present) || entries.iter().any(|e| e == absent) {
        fail(&format!("unexpected readdir entries: {entries:?}"));
    }

    cmd_verify_pattern(&[args[0].clone(), present.clone(), len.to_string()]);
}

fn cmd_rename_unlink(args: &[String]) {
    if args.len() != 4 {
        fail("usage: rename-unlink <dir> <old> <new> <drop>");
    }
    let dir = Path::new(&args[0]);
    let old_path = dir.join(&args[1]);
    let new_path = dir.join(&args[2]);
    let drop_path = dir.join(&args[3]);

    {
        let mut f = retry_eagain("create drop file", || File::create(&drop_path));
        f.write_all(b"ephemeral")
            .unwrap_or_else(|e| fail(&format!("write drop file: {e}")));
    }
    retry_eagain("rename", || fs::rename(&old_path, &new_path));
    retry_eagain("unlink", || fs::remove_file(&drop_path));
}

fn cmd_verify_rename_unlink(args: &[String]) {
    if args.len() != 5 {
        fail("usage: verify-rename-unlink <dir> <old> <new> <drop> <len>");
    }
    let dir = Path::new(&args[0]);
    let old_name = &args[1];
    let new_name = &args[2];
    let drop_name = &args[3];
    let len: usize = args[4].parse().unwrap_or_else(|_| fail("bad len"));

    for absent in [old_name, drop_name] {
        match fs::metadata(dir.join(absent)) {
            Ok(_) => fail(&format!("expected {absent:?} to be absent")),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => fail(&format!("stat {absent:?}: {e}")),
        }
    }

    let entries = retry_eagain("readdir after rename/unlink", || {
        fs::read_dir(dir)?
            .map(|r| r.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()
    });
    if !entries.iter().any(|e| e == new_name)
        || entries.iter().any(|e| e == old_name || e == drop_name)
    {
        fail(&format!("unexpected readdir entries: {entries:?}"));
    }

    cmd_verify_pattern(&[args[0].clone(), new_name.clone(), len.to_string()]);
}

fn acquire_lockfile(lockfile: &Path) {
    let deadline = Instant::now() + RETRY_LIMIT;
    loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lockfile)
        {
            Ok(f) => {
                drop(f);
                return;
            }
            Err(e)
                if (e.kind() == ErrorKind::AlreadyExists || is_retryable(&e))
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => fail(&format!("acquire lockfile: {e}")),
        }
    }
}

fn release_lockfile(lockfile: &Path) {
    retry_eagain("release lockfile", || fs::remove_file(lockfile));
}

fn cmd_append_writer(args: &[String]) {
    if args.len() < 4 {
        fail(
            "usage: append-writer <file> <writer-id> <count> <delay-ms> [lockfile] [--done <path>]",
        );
    }
    let file_path = Path::new(&args[0]);
    let writer_id: u32 = args[1].parse().unwrap_or_else(|_| fail("bad writer-id"));
    let count: u32 = args[2].parse().unwrap_or_else(|_| fail("bad count"));
    let delay_ms: u64 = args[3].parse().unwrap_or_else(|_| fail("bad delay-ms"));

    let mut lockfile: Option<&Path> = None;
    let mut done_file: Option<&Path> = None;
    let mut i = 4;
    while i < args.len() {
        if args[i] == "--done" {
            i += 1;
            if i >= args.len() {
                fail("--done requires a path");
            }
            done_file = Some(Path::new(&args[i]));
        } else if lockfile.is_none() {
            lockfile = Some(Path::new(&args[i]));
        } else {
            fail(&format!("unexpected arg {:?}", args[i]));
        }
        i += 1;
    }

    for seq in 0..count {
        let rec = format_record(writer_id, seq);
        if let Some(lf) = lockfile {
            acquire_lockfile(lf);
        }
        retry_eagain("open+append record", || {
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(file_path)?;
            f.write_all(&rec)?;
            drop(f);
            Ok(())
        });
        if let Some(lf) = lockfile {
            release_lockfile(lf);
        }
        if delay_ms > 0 {
            thread::sleep(Duration::from_millis(delay_ms));
        }
    }

    if let Some(done) = done_file {
        retry_eagain("link done marker to completed stream", || {
            symlink(file_path, done)
        });
    }
}

fn cmd_poll_reader(args: &[String]) {
    if args.len() != 3 {
        fail("usage: poll-reader <file> <done-file> <min-polls>");
    }
    let file_path = Path::new(&args[0]);
    let done_path = Path::new(&args[1]);
    let min_polls: usize = args[2].parse().unwrap_or_else(|_| fail("bad min-polls"));

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut polls = 0usize;
    let mut last_records = 0usize;

    loop {
        let mut buf = Vec::new();
        match File::open(file_path) {
            Ok(mut f) => match f.read_to_end(&mut buf) {
                Ok(_) => {
                    drop(f);
                    if buf.len() % RECORD_LEN != 0 {
                        fail(&format!(
                            "torn read: {} bytes is not a multiple of {RECORD_LEN}",
                            buf.len()
                        ));
                    }
                    let count = buf.len() / RECORD_LEN;
                    if count < last_records {
                        fail(&format!(
                            "record count regressed from {last_records} to {count}"
                        ));
                    }
                    for chunk in buf.chunks_exact(RECORD_LEN) {
                        if let Err(err) = parse_record(chunk) {
                            fail(&format!("torn/corrupt record during poll: {err}"));
                        }
                    }
                    last_records = count;
                    polls += 1;
                }
                Err(e) if is_retryable(&e) => {}
                Err(e) => fail(&format!("read during poll: {e}")),
            },
            Err(e) if e.kind() == ErrorKind::NotFound || is_retryable(&e) => {}
            Err(e) => fail(&format!("open during poll: {e}")),
        }

        let done_exists = match fs::metadata(done_path) {
            Ok(_) => true,
            Err(e) if e.kind() == ErrorKind::NotFound || is_retryable(&e) => false,
            Err(e) => fail(&format!("stat done marker: {e}")),
        };
        if done_exists && polls >= min_polls {
            let target = retry_eagain("readlink completed stream", || fs::read_link(done_path));
            assert_eq!(target, file_path);
            let linked = retry_eagain("read stream through another mount's link", || {
                fs::read(done_path)
            });
            let direct = retry_eagain("read completed stream", || fs::read(file_path));
            assert!(!direct.is_empty());
            assert_eq!(linked, direct);
            println!("polls={polls} last_records={last_records}");
            return;
        }
        if Instant::now() >= deadline {
            fail(&format!(
                "poll-reader timed out (polls={polls}, last_records={last_records}, done={done_exists})"
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn cmd_verify_records(args: &[String]) {
    if args.len() != 3 {
        fail("usage: verify-records <file> <writers-csv> <count-per-writer>");
    }
    let file_path = Path::new(&args[0]);
    let writers: Vec<u32> = args[1]
        .split(',')
        .map(|s| s.parse().unwrap_or_else(|_| fail("bad writer id")))
        .collect();
    let count_per_writer: u32 = args[2].parse().unwrap_or_else(|_| fail("bad count"));

    let data = retry_eagain("read records file", || fs::read(file_path));
    if data.len() % RECORD_LEN != 0 {
        fail(&format!(
            "records file size {} not a multiple of {RECORD_LEN}",
            data.len()
        ));
    }
    let expected_total = writers.len() * count_per_writer as usize;
    let actual_total = data.len() / RECORD_LEN;
    if actual_total != expected_total {
        fail(&format!(
            "expected {expected_total} records, found {actual_total}"
        ));
    }

    let mut seen: HashSet<(u32, u32)> = HashSet::with_capacity(expected_total);
    for chunk in data.chunks_exact(RECORD_LEN) {
        let pair = parse_record(chunk).unwrap_or_else(|e| fail(&e));
        if !seen.insert(pair) {
            fail(&format!("duplicate record W{:02}:{:05}", pair.0, pair.1));
        }
    }
    for &w in &writers {
        for seq in 0..count_per_writer {
            if !seen.contains(&(w, seq)) {
                fail(&format!("missing record W{w:02}:{seq:05}"));
            }
        }
    }
}

fn wait_for_stdin_go() {
    let mut line = String::new();
    let _ = io::BufReader::new(io::stdin()).read_line(&mut line);
}

fn cmd_write_unclosed_wait(args: &[String]) {
    if args.len() != 1 {
        fail("usage: write-unclosed-wait <file>");
    }
    let file_path = Path::new(&args[0]);
    let mut f = retry_eagain("open unclosed file", || File::create(file_path));
    f.write_all(&pattern_bytes(8192))
        .unwrap_or_else(|e| fail(&format!("write unclosed: {e}")));
    println!("ready");
    let _ = io::stdout().flush();
    wait_for_stdin_go();
    // Intentionally leave the file descriptor open so warden teardown publishes it.
    std::mem::forget(f);
}

fn cmd_pager_restart_io(args: &[String]) {
    if args.len() != 5 {
        fail("usage: pager-restart-io <dir> <file1> <len1> <file2> <len2>");
    }
    let dir = Path::new(&args[0]);
    let file1_path = dir.join(&args[1]);
    let len1: usize = args[2].parse().unwrap_or_else(|_| fail("bad len1"));
    let file2_path = dir.join(&args[3]);
    let len2: usize = args[4].parse().unwrap_or_else(|_| fail("bad len2"));

    retry_eagain("create_dir_all", || fs::create_dir_all(dir));
    let data1 = pattern_bytes(len1);
    {
        let mut f1 = retry_eagain("create file1", || File::create(&file1_path));
        f1.write_all(&data1)
            .unwrap_or_else(|e| fail(&format!("write file1: {e}")));
    }

    let data2 = pattern_bytes(len2);
    let split = len2 / 2;
    let mut f2 = retry_eagain("create file2", || File::create(&file2_path));
    f2.write_all(&data2[..split])
        .unwrap_or_else(|e| fail(&format!("write file2 part 1: {e}")));

    println!("ready");
    let _ = io::stdout().flush();
    wait_for_stdin_go();

    f2.write_all(&data2[split..])
        .unwrap_or_else(|e| fail(&format!("write file2 part 2: {e}")));
    drop(f2);

    let got1 = retry_eagain("read file1 after restart", || fs::read(&file1_path));
    if got1 != data1 {
        fail(&format!(
            "file1 mismatch after restart: {} vs {} bytes",
            got1.len(),
            data1.len()
        ));
    }
}

fn cmd_stop_resume(args: &[String]) {
    if args.len() != 5 {
        fail("usage: stop-resume <dir> <file1> <len1> <file2> <len2>");
    }
    let dir = Path::new(&args[0]);
    let file1_path = dir.join(&args[1]);
    let len1: usize = args[2].parse().unwrap_or_else(|_| fail("bad len1"));
    let file2_path = dir.join(&args[3]);
    let len2: usize = args[4].parse().unwrap_or_else(|_| fail("bad len2"));

    retry_eagain("create_dir_all", || fs::create_dir_all(dir));
    let data1 = pattern_bytes(len1);
    {
        let mut f1 = retry_eagain("create file1", || File::create(&file1_path));
        f1.write_all(&data1)
            .unwrap_or_else(|e| fail(&format!("write file1: {e}")));
    }
    let ino1 = retry_eagain("stat file1 before stop", || fs::metadata(&file1_path)).ino();

    println!("ready");
    let _ = io::stdout().flush();
    wait_for_stdin_go();

    let meta_after = retry_eagain("stat file1 after resume", || fs::metadata(&file1_path));
    if meta_after.ino() != ino1 {
        fail(&format!(
            "file1 inode changed across resume: before={ino1} after={}",
            meta_after.ino()
        ));
    }
    if meta_after.len() as usize != len1 {
        fail(&format!(
            "file1 size changed across resume: {} != {len1}",
            meta_after.len()
        ));
    }
    let got1 = retry_eagain("read file1 after resume", || fs::read(&file1_path));
    if got1 != data1 {
        fail(&format!(
            "file1 content mismatch after resume: {} vs {} bytes",
            got1.len(),
            data1.len()
        ));
    }

    let data2 = pattern_bytes(len2);
    {
        let mut f2 = retry_eagain("create file2", || File::create(&file2_path));
        f2.write_all(&data2)
            .unwrap_or_else(|e| fail(&format!("write file2: {e}")));
    }
    println!("resumed-ok");
    let _ = io::stdout().flush();
}

fn cmd_hold_and_release(args: &[String]) {
    if args.len() != 2 {
        fail("usage: hold-and-release <file|dir|cwd|lock|symlink> <dir>");
    }
    let kind = args[0].as_str();
    let dir = Path::new(&args[1]);
    let probe_dir = dir.join("probe");
    retry_eagain("create_dir_all", || fs::create_dir_all(&probe_dir));

    let mut held_file: Option<File> = None;
    let mut held_dir: Option<File> = None;
    let mut held_lock: Option<File> = None;
    let link_path = dir.join("local_sym");

    match kind {
        "file" => {
            let mut f = retry_eagain("create held file", || File::create(dir.join("held.txt")));
            f.write_all(b"held-part1")
                .unwrap_or_else(|e| fail(&format!("write held file: {e}")));
            held_file = Some(f);
        }
        "dir" => {
            let d = retry_eagain("open held dir", || File::open(dir));
            held_dir = Some(d);
        }
        "cwd" => {
            env::set_current_dir(dir).unwrap_or_else(|e| fail(&format!("chdir to volume: {e}")));
        }
        "lock" => {
            let mut f = retry_eagain("create locked file", || {
                File::create(dir.join("locked.txt"))
            });
            f.write_all(b"locked")
                .unwrap_or_else(|e| fail(&format!("write locked file: {e}")));
            f.lock()
                .unwrap_or_else(|e| fail(&format!("flock held file: {e}")));
            held_lock = Some(f);
        }
        "symlink" => {
            symlink("target.txt", &link_path)
                .unwrap_or_else(|e| fail(&format!("create local symlink: {e}")));
        }
        other => fail(&format!("unknown hold kind {other:?}")),
    }

    let mut stdin = io::BufReader::new(io::stdin());
    println!("ready");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = stdin.read_line(&mut line);

    // Prove the guest can still write to the volume after a refused snapshot.
    let probe_path = probe_dir.join("after_refusal.txt");
    {
        let mut p = retry_eagain("write probe after refusal", || File::create(&probe_path));
        p.write_all(b"still-writable")
            .unwrap_or_else(|e| fail(&format!("write probe: {e}")));
    }

    match kind {
        "file" => {
            if let Some(mut f) = held_file.take() {
                f.write_all(b"-part2")
                    .unwrap_or_else(|e| fail(&format!("write held file part2: {e}")));
            }
        }
        "dir" => {
            drop(held_dir.take());
        }
        "cwd" => {
            env::set_current_dir("/").unwrap_or_else(|e| fail(&format!("chdir /: {e}")));
        }
        "lock" => {
            if let Some(f) = held_lock.take() {
                f.unlock().unwrap_or_else(|e| fail(&format!("unlock: {e}")));
            }
        }
        "symlink" => {
            retry_eagain("unlink local symlink", || fs::remove_file(&link_path));
        }
        _ => unreachable!(),
    }

    println!("released");
    let _ = io::stdout().flush();
    line.clear();
    let _ = stdin.read_line(&mut line);

    let got = retry_eagain("verify probe", || fs::read(&probe_path));
    if got != b"still-writable" {
        fail(&format!("probe mismatch: {got:?}"));
    }
}

fn cmd_ready_sleep() {
    println!("ready");
    let _ = io::stdout().flush();
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        fail("missing subcommand");
    }
    match args[0].as_str() {
        "write-pattern" => cmd_write_pattern(&args[1..]),
        "verify-pattern" => cmd_verify_pattern(&args[1..]),
        "check-ro" => cmd_check_ro(&args[1..]),
        "unlink-file" => cmd_unlink_file(&args[1..]),
        "verify-absent" => cmd_verify_absent(&args[1..]),
        "rename-unlink" => cmd_rename_unlink(&args[1..]),
        "verify-rename-unlink" => cmd_verify_rename_unlink(&args[1..]),
        "append-writer" => cmd_append_writer(&args[1..]),
        "poll-reader" => cmd_poll_reader(&args[1..]),
        "verify-records" => cmd_verify_records(&args[1..]),
        "write-unclosed-wait" => cmd_write_unclosed_wait(&args[1..]),
        "pager-restart-io" => cmd_pager_restart_io(&args[1..]),
        "stop-resume" => cmd_stop_resume(&args[1..]),
        "hold-and-release" => cmd_hold_and_release(&args[1..]),
        "ready-sleep" => cmd_ready_sleep(),
        other => fail(&format!("unknown subcommand {other:?}")),
    }
}
