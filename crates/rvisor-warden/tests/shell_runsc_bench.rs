#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Three-column (`native | runsc | rvisor`) start-up of stock Ubuntu `bash` in the
//! `cargo xtask fixtures --ubuntu` root, on the same machine in the same run:
//!
//! ```sh
//! cargo test --release -p rvisor-warden --test shell_runsc_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! - native: `unshare -Urm`, the root bind-mounted read-only with the host `/dev` and
//!   `/proc` bound in, `chroot`.
//! - runsc: `runsc --rootless --platform=systrap do -root <root>` (memory overlay).
//! - rvisor: `rvisor-warden --platform systrap --rootfs <root> --run /bin/bash`, which
//!   copies the root into memory at start; two rvisor-only rows split that cost out.
//!
//! Interactive rows run under `setsid -c` on a host pty this test opens. The rc files
//! of the image set `PS1` themselves, so the prompt is found through `debian_chroot`,
//! which they put at its front: `(<MARKER>)root@...`. `RVISOR_SHELL_BENCH_N` sets the
//! number of cold runs (default 20). A column whose tools are missing prints `SKIP`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

const MARKER: &str = "rvsb-7f3a";
const PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const ROUND_TRIPS: usize = 50;
const RUN_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const O_NOCTTY: i32 = 0o400;
const NATIVE_SH: &str = r#"unset PWD; mount --bind "$0" "$0" && mount -o remount,bind,ro "$0" && mount --rbind /dev "$0/dev" && mount --rbind /proc "$0/proc" && exec chroot "$0" "$@""#;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Col {
    Native,
    Runsc,
    Rvisor,
}

const COLS: [Col; 3] = [Col::Native, Col::Runsc, Col::Rvisor];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Row {
    BashC,
    BashLc,
    Prompt,
    Exit,
    Pss,
    RoundTrip,
    NativeWrapper,
    PssBashOnly,
    CopyRoot,
    EmptyRoot,
}

impl Row {
    fn label(self) -> &'static str {
        match self {
            Row::BashC => "`bash -c true`, spawn to exit",
            Row::BashLc => "`bash -lc true`, spawn to exit",
            Row::Prompt => "`bash -i` on a pty, spawn to first prompt bytes",
            Row::Exit => "`bash -i`, `exit` sent to process exit",
            Row::Pss => "PSS at the prompt, whole process tree (one sample)",
            Row::RoundTrip => "`echo` round trip at the prompt (50 in one session)",
            Row::NativeWrapper => "native wrapper to `/bin/true` (inside every native cell)",
            Row::PssBashOnly => "PSS at the prompt, root of `bash` and its libraries only",
            Row::CopyRoot => "warden `--rootfs <ubuntu>` to exec failure (host init + root copy)",
            Row::EmptyRoot => "warden `--rootfs <empty dir>` to exec failure (host init)",
        }
    }

    fn unit(self) -> &'static str {
        if matches!(self, Row::Pss | Row::PssBashOnly) {
            "MiB"
        } else {
            "ms"
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-shell-bench-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `(pid, ppid, comm)` of every process the host shows.
fn processes() -> Vec<(i32, i32, String)> {
    let mut out = Vec::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = stat[open + 1..close].to_owned();
        let ppid = stat[close + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok());
        if let Some(ppid) = ppid {
            out.push((pid, ppid, comm));
        }
    }
    out
}

/// `root` and everything descended from it, with names.
fn tree(root: i32) -> Vec<(i32, String)> {
    let procs = processes();
    let mut kids: HashMap<i32, Vec<(i32, String)>> = HashMap::new();
    let mut found = vec![(root, String::new())];
    for (pid, ppid, comm) in procs {
        if pid == root {
            found[0].1 = comm;
        } else {
            kids.entry(ppid).or_default().push((pid, comm));
        }
    }
    let mut i = 0;
    while i < found.len() {
        if let Some(children) = kids.remove(&found[i].0) {
            found.extend(children);
        }
        i += 1;
    }
    found
}

/// A spawned process: it and everything under it are killed and the child reaped on drop.
struct Tracked {
    child: Child,
    exited: Option<ExitStatus>,
}

impl Tracked {
    fn spawn(mut cmd: Command) -> Result<Self, String> {
        let child = cmd.spawn().map_err(|e| format!("spawn {cmd:?}: {e}"))?;
        Ok(Self {
            child,
            exited: None,
        })
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn wait(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.exited = Some(status);
                    return Ok(status);
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_micros(100)),
                Ok(None) => return Err(format!("still running after {timeout:?}")),
                Err(e) => return Err(format!("wait: {e}")),
            }
        }
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if self.exited.is_some() {
            return;
        }
        for (pid, _) in tree(self.pid()).into_iter().rev() {
            if let Some(pid) = Pid::from_raw(pid) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.wait(Duration::from_secs(10));
    }
}

struct Ctx {
    root: PathBuf,
    warden: PathBuf,
    runsc: Option<PathBuf>,
    tmp: TempDir,
    empty_root: TempDir,
    bash_root: Option<TempDir>,
    out: TempDir,
    skip: BTreeMap<Col, String>,
    tty_skip: BTreeMap<Col, String>,
}

impl Ctx {
    fn bash(&self, col: Col, args: &[&str], tty: bool) -> Command {
        self.command(col, &self.root, "/bin/bash", args, tty)
    }

    fn command(&self, col: Col, root: &Path, prog: &str, args: &[&str], tty: bool) -> Command {
        let mut argv: Vec<String> = match col {
            Col::Native => vec![
                "unshare".into(),
                "-Urm".into(),
                "sh".into(),
                "-c".into(),
                NATIVE_SH.into(),
                root.display().to_string(),
                prog.into(),
            ],
            Col::Runsc => vec![
                self.runsc.as_ref().expect("runsc").display().to_string(),
                "--platform=systrap".into(),
                "--rootless".into(),
                "--ignore-cgroups".into(),
                "--network=none".into(),
                "do".into(),
                "-quiet".into(),
                "-root".into(),
                root.display().to_string(),
                "-cwd".into(),
                "/".into(),
                prog.into(),
            ],
            Col::Rvisor => {
                let mut v = vec![
                    self.warden.display().to_string(),
                    "--platform".into(),
                    "systrap".into(),
                ];
                if tty {
                    v.push("--tty".into());
                }
                v.extend([
                    "--rootfs".into(),
                    root.display().to_string(),
                    "--run".into(),
                    prog.into(),
                    "--".into(),
                ]);
                v
            }
        };
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        if tty {
            argv.splice(0..0, ["setsid".into(), "-w".into(), "-c".into()]);
        }
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .env("PATH", PATH_ENV)
            .env("HOME", "/root")
            .env("TERM", "vt100")
            .env("HISTFILE", "")
            .env("TMPDIR", &self.tmp.0)
            .env("debian_chroot", MARKER);
        cmd
    }

    fn files(&self, name: &str) -> (PathBuf, PathBuf) {
        (
            self.out.0.join(format!("{name}.out")),
            self.out.0.join(format!("{name}.err")),
        )
    }
}

fn tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let start = text.len().saturating_sub(600);
    let start = (start..text.len())
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    text[start..].trim().to_owned()
}

/// Spawn to exit of `cmd` with stdin `/dev/null` and output to files; ms.
fn timed_batch(ctx: &Ctx, mut cmd: Command, want_ok: bool, name: &str) -> Result<f64, String> {
    let (out, err) = ctx.files(name);
    cmd.stdin(Stdio::null())
        .stdout(File::create(&out).map_err(|e| e.to_string())?)
        .stderr(File::create(&err).map_err(|e| e.to_string())?);
    let t0 = Instant::now();
    let mut p = Tracked::spawn(cmd)?;
    let status = p.wait(RUN_TIMEOUT)?;
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    if status.success() != want_ok {
        return Err(format!(
            "{status}; stdout: {:?}; stderr: {:?}",
            tail(&out),
            tail(&err)
        ));
    }
    Ok(ms)
}

/// Bytes read from a pty master by a thread, each read stamped with its arrival.
#[derive(Default)]
struct ScreenBuf {
    bytes: Vec<u8>,
    marks: Vec<(usize, Instant)>,
    closed: bool,
}

struct Screen {
    buf: Arc<(Mutex<ScreenBuf>, Condvar)>,
    input: File,
    pos: usize,
    done: mpsc::Receiver<()>,
}

impl Screen {
    fn new(master: File) -> Result<Self, String> {
        let input = master.try_clone().map_err(|e| e.to_string())?;
        let buf = Arc::new((Mutex::new(ScreenBuf::default()), Condvar::new()));
        let (tx, done) = mpsc::channel();
        let sink = Arc::clone(&buf);
        let mut src = master;
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                let n = src.read(&mut chunk);
                let now = Instant::now();
                let mut b = sink.0.lock().unwrap();
                match n {
                    Ok(n) if n > 0 => {
                        b.bytes.extend_from_slice(&chunk[..n]);
                        let end = b.bytes.len();
                        b.marks.push((end, now));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    _ => {
                        b.closed = true;
                        sink.1.notify_all();
                        break;
                    }
                }
                sink.1.notify_all();
            }
            let _ = tx.send(());
        });
        Ok(Self {
            buf,
            input,
            pos: 0,
            done,
        })
    }

    fn send(&mut self, bytes: &[u8]) -> Result<Instant, String> {
        self.input
            .write_all(bytes)
            .map_err(|e| format!("write pty: {e}"))?;
        Ok(Instant::now())
    }

    /// Arrival time of the read that completed the next `pat` after the last match.
    fn expect(&mut self, pat: &str, timeout: Duration) -> Result<Instant, String> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.buf;
        let mut b = lock.lock().unwrap();
        loop {
            let rest = &b.bytes[self.pos..];
            if let Some(i) = rest.windows(pat.len()).position(|w| w == pat.as_bytes()) {
                let end = self.pos + i + pat.len();
                self.pos = end;
                let at = b.marks.iter().find(|(e, _)| *e >= end).expect("mark").1;
                return Ok(at);
            }
            let now = Instant::now();
            if b.closed || now >= deadline {
                let start = b.bytes.len().saturating_sub(400);
                return Err(format!(
                    "{} waiting for {pat:?}; last output: {:?}",
                    if b.closed { "pty closed" } else { "timed out" },
                    String::from_utf8_lossy(&b.bytes[start..])
                ));
            }
            b = cv.wait_timeout(b, deadline - now).unwrap().0;
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.done.recv_timeout(Duration::from_secs(2));
    }
}

fn host_pty() -> Result<(File, File), String> {
    let e = |what: &str, err: rustix::io::Errno| format!("{what}: {err}");
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .map_err(|err| e("openpt", err))?;
    grantpt(&master).map_err(|err| e("grantpt", err))?;
    unlockpt(&master).map_err(|err| e("unlockpt", err))?;
    let ws = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&master, ws).map_err(|err| e("tcsetwinsize", err))?;
    let name = ptsname(&master, Vec::new()).map_err(|err| e("ptsname", err))?;
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY)
        .open(name.to_str().unwrap_or_default())
        .map_err(|err| format!("open pty slave: {err}"))?;
    Ok((File::from(master), slave))
}

/// `bash -i` on a fresh host pty; `screen` is dropped after `proc`.
struct Session {
    proc: Tracked,
    screen: Screen,
    t0: Instant,
    err: PathBuf,
}

impl Session {
    fn start(ctx: &Ctx, col: Col, mut cmd: Command, name: &str) -> Result<Self, String> {
        let (master, slave) = host_pty()?;
        let (_, err) = ctx.files(name);
        let clone = |f: &File| f.try_clone().map_err(|e| e.to_string());
        cmd.stdin(clone(&slave)?).stdout(clone(&slave)?);
        if col == Col::Rvisor {
            cmd.stderr(File::create(&err).map_err(|e| e.to_string())?);
        } else {
            cmd.stderr(slave);
        }
        let screen = Screen::new(master)?;
        let t0 = Instant::now();
        let proc = Tracked::spawn(cmd)?;
        Ok(Self {
            proc,
            screen,
            t0,
            err,
        })
    }

    fn fail(&self, e: String) -> String {
        let warden = tail(&self.err);
        if warden.is_empty() {
            e
        } else {
            format!("{e}; warden stderr: {warden:?}")
        }
    }

    fn prompt(&mut self) -> Result<Instant, String> {
        let p = format!("({MARKER})");
        self.screen
            .expect(&p, RUN_TIMEOUT)
            .map_err(|e| self.fail(e))
    }

    fn exit(&mut self) -> Result<f64, String> {
        let t = self.screen.send(b"exit\r")?;
        let status = self.proc.wait(RUN_TIMEOUT).map_err(|e| self.fail(e))?;
        let ms = t.elapsed().as_secs_f64() * 1e3;
        if !status.success() {
            return Err(self.fail(format!("exit: {status}")));
        }
        Ok(ms)
    }
}

/// Spawn to prompt, then `exit` to process exit; ms each.
fn timed_prompt(ctx: &Ctx, col: Col, name: &str) -> Result<(f64, f64), String> {
    let mut s = Session::start(ctx, col, ctx.bash(col, &["-i"], true), name)?;
    let at = s.prompt()?;
    let prompt_ms = at.duration_since(s.t0).as_secs_f64() * 1e3;
    Ok((prompt_ms, s.exit()?))
}

/// PSS of the tree at the prompt (KiB, with a per-name breakdown) and the round trips (ms).
fn prompt_session(ctx: &Ctx, col: Col) -> Result<(u64, String, Vec<f64>), String> {
    let cmd = ctx.bash(col, &["-i"], true);
    let mut s = Session::start(ctx, col, cmd, &format!("session-{col:?}"))?;
    s.prompt()?;
    let (pss, detail) = tree_pss(s.proc.pid())?;
    let mut rts = Vec::with_capacity(ROUND_TRIPS);
    for i in 0..ROUND_TRIPS {
        let t = s.screen.send(format!("echo rt{i}\"\"z\r").as_bytes())?;
        let at = s
            .screen
            .expect(&format!("rt{i}z\r\n"), RUN_TIMEOUT)
            .map_err(|e| s.fail(e))?;
        rts.push(at.duration_since(t).as_secs_f64() * 1e3);
        s.prompt()?;
    }
    s.exit()?;
    Ok((pss, detail, rts))
}

/// PSS of the warden at the prompt of `bash -i` in a root of `bash` and its libraries only.
fn bash_only_pss(ctx: &Ctx, root: &Path) -> Result<(u64, String), String> {
    let mut cmd = ctx.command(Col::Rvisor, root, "/bin/bash", &["-i"], true);
    cmd.env("PS1", format!("({MARKER})$ "));
    let mut s = Session::start(ctx, Col::Rvisor, cmd, "session-bash-only")?;
    s.prompt()?;
    let pss = tree_pss(s.proc.pid())?;
    s.exit()?;
    Ok(pss)
}

/// `/bin/bash` with the libraries it loads, copied out of `root`.
fn bash_only_root(root: &Path) -> Result<TempDir, String> {
    let dir = TempDir::new("bash-root");
    let lib = "usr/lib/x86_64-linux-gnu";
    for d in ["usr/bin", lib, "lib64", "root"] {
        fs::create_dir_all(dir.0.join(d)).map_err(|e| e.to_string())?;
    }
    for f in [
        "usr/bin/bash".to_owned(),
        format!("{lib}/libtinfo.so.6"),
        format!("{lib}/libc.so.6"),
        "lib64/ld-linux-x86-64.so.2".to_owned(),
    ] {
        fs::copy(root.join(&f), dir.0.join(&f)).map_err(|e| format!("copy {f}: {e}"))?;
    }
    for (link, to) in [("bin", "usr/bin"), ("lib", "usr/lib")] {
        std::os::unix::fs::symlink(to, dir.0.join(link)).map_err(|e| e.to_string())?;
    }
    Ok(dir)
}

fn tree_pss(root: i32) -> Result<(u64, String), String> {
    let mut total = 0;
    let mut by_name: BTreeMap<String, (u32, u64)> = BTreeMap::new();
    let mut memfds: HashMap<(u64, u64), u64> = HashMap::new();
    for (pid, comm) in tree(root) {
        let path = format!("/proc/{pid}/smaps_rollup");
        let text = fs::read_to_string(&path).map_err(|e| format!("{path} ({comm}): {e}"))?;
        let kib: u64 = text
            .lines()
            .find_map(|l| l.strip_prefix("Pss:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
            .ok_or_else(|| format!("no Pss in {path}"))?;
        total += kib;
        let e = by_name.entry(comm).or_default();
        e.0 += 1;
        e.1 += kib;
        for fd in fs::read_dir(format!("/proc/{pid}/fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let is_memfd =
                fs::read_link(fd.path()).is_ok_and(|t| t.to_string_lossy().starts_with("/memfd:"));
            if let Some(m) = is_memfd.then(|| fs::metadata(fd.path()).ok()).flatten() {
                memfds.insert((m.dev(), m.ino()), m.blocks() / 2);
            }
        }
    }
    let mut detail: Vec<String> = by_name
        .iter()
        .map(|(n, (c, k))| format!("{n} x{c} {:.1}", *k as f64 / 1024.0))
        .collect();
    detail.push(format!(
        "memfd allocated, held by fds, not additive {:.1}",
        memfds.values().sum::<u64>() as f64 / 1024.0
    ));
    Ok((total, detail.join(", ")))
}

fn loadavg() -> String {
    fs::read_to_string("/proc/loadavg")
        .unwrap_or_default()
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
}

fn probe(cmd: &mut Command) -> Result<String, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("{cmd:?}: {e}"))?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{cmd:?} timed out"));
        }
        thread::sleep(Duration::from_millis(5));
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        return Err(format!(
            "{cmd:?}: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(text)
}

fn ubuntu_root() -> Result<PathBuf, String> {
    let dir = std::env::var_os("RVISOR_UBUNTU_FIXTURE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-linux-gnu")
        });
    let root = dir.join("ubuntu-rootfs");
    if root.join("usr/bin/bash").is_file() {
        Ok(root)
    } else {
        Err(format!(
            "no Ubuntu root at {}: run `cargo xtask fixtures --ubuntu`",
            root.display()
        ))
    }
}

fn failed(cells: &BTreeMap<(Row, Col), Cell>, row: Row, col: Col) -> bool {
    cells.get(&(row, col)).is_some_and(|c| c.error.is_some())
}

fn stats(samples: &[f64]) -> (f64, f64, f64, f64) {
    let mut s = samples.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    let med = if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    };
    let p90 = s[(n * 9).div_ceil(10).max(1) - 1];
    (s[0], med, p90, s[n - 1])
}

#[derive(Default)]
struct Cell {
    samples: Vec<f64>,
    error: Option<String>,
}

impl Cell {
    fn push(&mut self, r: Result<f64, String>) {
        match r {
            Ok(v) => self.samples.push(v),
            Err(e) => self.error = Some(e),
        }
    }

    fn show(&self, row: Row) -> String {
        if let Some(e) = &self.error {
            let short: String = e.chars().take(70).collect();
            return format!(
                "FAILED after {} ok: {}",
                self.samples.len(),
                short.replace('|', "/")
            );
        }
        if self.samples.is_empty() {
            return "—".into();
        }
        let (min, med, p90, max) = stats(&self.samples);
        let (u, d) = (row.unit(), if row == Row::RoundTrip { 2 } else { 1 });
        if self.samples.len() == 1 {
            format!("{med:.d$} {u}")
        } else {
            format!("{med:.d$} {u} ({min:.d$} / {p90:.d$} / {max:.d$})")
        }
    }
}

#[test]
#[ignore = "benchmark"]
fn bench_bash_startup_native_runsc_rvisor() {
    let n: usize = std::env::var("RVISOR_SHELL_BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let root = match ubuntu_root() {
        Ok(r) => r,
        Err(e) => {
            for col in COLS {
                println!("SKIP: {col:?}: {e}");
            }
            return;
        }
    };
    let warden = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"));
    let mut skip = BTreeMap::new();
    let mut tty_skip = BTreeMap::new();

    let runsc = ["/usr/local/bin/runsc", "/usr/bin/runsc"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file());
    let runsc_version = match &runsc {
        Some(p) => probe(Command::new(p).arg("--version"))
            .map(|v| v.lines().next().unwrap_or_default().to_owned())
            .unwrap_or_else(|e| {
                skip.insert(Col::Runsc, format!("runsc --version failed: {e}"));
                String::new()
            }),
        None => {
            skip.insert(Col::Runsc, "runsc not installed".to_owned());
            String::new()
        }
    };
    if let Err(e) = probe(Command::new("unshare").args(["-Urm", "true"])) {
        skip.insert(Col::Native, format!("unshare -Urm unavailable: {e}"));
    }
    if let Err(e) = probe(Command::new("setsid").args(["-w", "true"])) {
        for col in COLS {
            tty_skip.insert(col, format!("setsid unavailable: {e}"));
        }
    }
    match probe(Command::new(&warden).arg("--help")) {
        Ok(help) if help.contains("--tty") => {}
        Ok(_) => {
            tty_skip.insert(
                Col::Rvisor,
                "this rvisor-warden has no --tty (kernel PR #422)".to_owned(),
            );
        }
        Err(e) => {
            skip.insert(Col::Rvisor, format!("rvisor-warden --help failed: {e}"));
        }
    }
    for (col, why) in &skip {
        println!("SKIP: {col:?}: {why}");
    }
    for (col, why) in &tty_skip {
        println!("SKIP: {col:?} interactive rows: {why}");
    }

    let ctx = Ctx {
        root,
        warden,
        runsc,
        tmp: TempDir::new("tmp"),
        empty_root: TempDir::new("empty-root"),
        bash_root: None,
        out: TempDir::new("out"),
        skip,
        tty_skip,
    };
    let mut ctx = ctx;
    if !ctx.skip.contains_key(&Col::Rvisor) && !ctx.tty_skip.contains_key(&Col::Rvisor) {
        match bash_only_root(&ctx.root) {
            Ok(dir) => ctx.bash_root = Some(dir),
            Err(e) => println!("SKIP: Rvisor bash-only root: {e}"),
        }
    }
    let load_start = loadavg();
    let mut cells: BTreeMap<(Row, Col), Cell> = BTreeMap::new();
    let mut warm_up: BTreeMap<(Row, Col), Cell> = BTreeMap::new();

    for i in 0..=n {
        let cells = if i == 0 { &mut warm_up } else { &mut cells };
        let mut order = COLS;
        order.rotate_left(i % 3);
        for col in order {
            if ctx.skip.contains_key(&col) {
                continue;
            }
            if col == Col::Native && !failed(cells, Row::NativeWrapper, col) {
                let cmd = ctx.command(col, &ctx.root, "/bin/true", &[], false);
                let r = timed_batch(&ctx, cmd, true, "wrapper");
                cells.entry((Row::NativeWrapper, col)).or_default().push(r);
            }
            for (row, args) in [(Row::BashC, "-c"), (Row::BashLc, "-lc")] {
                if !failed(cells, row, col) {
                    let r = timed_batch(&ctx, ctx.bash(col, &[args, "true"], false), true, "batch");
                    cells.entry((row, col)).or_default().push(r);
                }
            }
            if !ctx.tty_skip.contains_key(&col) && !failed(cells, Row::Prompt, col) {
                match timed_prompt(&ctx, col, "prompt") {
                    Ok((p, e)) => {
                        cells.entry((Row::Prompt, col)).or_default().push(Ok(p));
                        cells.entry((Row::Exit, col)).or_default().push(Ok(e));
                    }
                    Err(e) => cells.entry((Row::Prompt, col)).or_default().push(Err(e)),
                }
            }
            if col == Col::Rvisor {
                let mut split = [
                    (Row::CopyRoot, ctx.root.clone()),
                    (Row::EmptyRoot, ctx.empty_root.0.clone()),
                ];
                if i % 2 == 1 {
                    split.reverse();
                }
                for (row, dir) in split {
                    if failed(cells, row, col) {
                        continue;
                    }
                    let mut cmd = Command::new(&ctx.warden);
                    cmd.env_clear()
                        .env("PATH", PATH_ENV)
                        .env("TMPDIR", &ctx.tmp.0)
                        .args([
                            "--platform".as_ref(),
                            "systrap".as_ref(),
                            "--rootfs".as_ref(),
                            dir.as_os_str(),
                            "--run".as_ref(),
                            "/rvsb-missing".as_ref(),
                        ]);
                    let r = timed_batch(&ctx, cmd, false, "split");
                    let (_, err) = ctx.files("split");
                    let r = r.and_then(|ms| {
                        if fs::read_to_string(&err)
                            .unwrap_or_default()
                            .contains("/rvsb-missing")
                        {
                            Ok(ms)
                        } else {
                            Err(format!("unexpected failure: {:?}", tail(&err)))
                        }
                    });
                    cells.entry((row, col)).or_default().push(r);
                }
            }
        }
    }

    let mut pss_detail = BTreeMap::new();
    let mut order = COLS;
    order.rotate_left(n % 3);
    for col in order {
        if ctx.skip.contains_key(&col) || ctx.tty_skip.contains_key(&col) {
            continue;
        }
        match prompt_session(&ctx, col) {
            Ok((pss, detail, rts)) => {
                cells
                    .entry((Row::Pss, col))
                    .or_default()
                    .push(Ok(pss as f64 / 1024.0));
                pss_detail.insert(col, detail);
                let cell = cells.entry((Row::RoundTrip, col)).or_default();
                for rt in rts {
                    cell.push(Ok(rt));
                }
            }
            Err(e) => cells.entry((Row::Pss, col)).or_default().push(Err(e)),
        }
    }
    if let Some(dir) = &ctx.bash_root {
        match bash_only_pss(&ctx, &dir.0) {
            Ok((pss, detail)) => {
                cells
                    .entry((Row::PssBashOnly, Col::Rvisor))
                    .or_default()
                    .push(Ok(pss as f64 / 1024.0));
                pss_detail.insert(
                    Col::Rvisor,
                    format!(
                        "{}; bash-only root: {detail}",
                        pss_detail.get(&Col::Rvisor).cloned().unwrap_or_default()
                    ),
                );
            }
            Err(e) => cells
                .entry((Row::PssBashOnly, Col::Rvisor))
                .or_default()
                .push(Err(e)),
        }
    }
    let load_end = loadavg();

    println!();
    println!("=== bash in the stock Ubuntu root: native | runsc | rvisor ===");
    println!(
        "cold_runs={n} (after 1 discarded warm-up) round_trips={ROUND_TRIPS} loadavg_start={load_start} loadavg_end={load_end} cpus={}",
        thread::available_parallelism().map_or(0, |p| p.get())
    );
    println!(
        "runsc={} runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=none do (overlay all:memory) rvisor_flags=--platform systrap --rootfs",
        if runsc_version.is_empty() {
            "-"
        } else {
            &runsc_version
        }
    );
    println!();
    println!("| Row: median (min / p90 / max) | native | runsc (systrap) | rvisor (systrap) |");
    println!("|---|---|---|---|");
    let rows = [
        Row::BashC,
        Row::BashLc,
        Row::Prompt,
        Row::Exit,
        Row::Pss,
        Row::RoundTrip,
        Row::NativeWrapper,
        Row::CopyRoot,
        Row::EmptyRoot,
        Row::PssBashOnly,
    ];
    for row in rows {
        let mut line = format!("| {} |", row.label());
        for col in COLS {
            let interactive = matches!(
                row,
                Row::Prompt | Row::Exit | Row::Pss | Row::RoundTrip | Row::PssBashOnly
            );
            let text = if let Some(why) = ctx.skip.get(&col) {
                format!("— (SKIP: {why})")
            } else if let Some(why) = ctx.tty_skip.get(&col).filter(|_| interactive) {
                format!("— (SKIP: {why})")
            } else if matches!(row, Row::CopyRoot | Row::EmptyRoot | Row::PssBashOnly)
                && col != Col::Rvisor
            {
                "— (rvisor only)".to_owned()
            } else if row == Row::NativeWrapper && col != Col::Native {
                "— (native only)".to_owned()
            } else if row == Row::Exit && failed(&cells, Row::Prompt, col) {
                "— (no prompt)".to_owned()
            } else if row == Row::RoundTrip && failed(&cells, Row::Pss, col) {
                "— (session failed, see PSS)".to_owned()
            } else {
                cells.get(&(row, col)).map_or("—".into(), |c| c.show(row))
            };
            line.push_str(&format!(" {text} |"));
        }
        println!("{line}");
    }
    println!();
    for (col, d) in &pss_detail {
        println!("pss_detail {col:?} (MiB): {d}");
    }
    let med = |row: Row| {
        cells
            .get(&(row, Col::Rvisor))
            .filter(|c| c.error.is_none() && !c.samples.is_empty())
            .map(|c| stats(&c.samples).1)
    };
    for row in [Row::BashC, Row::BashLc, Row::Prompt] {
        if let (Some(copy), Some(total)) = (med(Row::CopyRoot), med(row)) {
            println!(
                "rvisor copy row median / {} median: {:.0} %",
                row.label(),
                100.0 * copy / total
            );
        }
    }
    for ((row, col), cell) in &cells {
        if let Some(e) = &cell.error {
            println!("FAILURE {col:?} / {}: {e}", row.label());
        }
    }
}

#[test]
fn stats_pick_nearest_rank_p90() {
    let v: Vec<f64> = (1..=20).map(f64::from).collect();
    assert_eq!(stats(&v), (1.0, 10.5, 18.0, 20.0));
    assert_eq!(stats(&[5.0]), (5.0, 5.0, 5.0, 5.0));
}
