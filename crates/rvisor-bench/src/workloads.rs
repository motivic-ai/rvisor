//! Real-workload rows (`native` | `runsc` | `rvisor`): the same root directory and the same command
//! in every column, one fresh sandbox per run (issue 353).
//!
//! - native: `unshare -Ur --root=<root> <argv>`
//! - runsc: an OCI bundle whose `root.path` is `<root>`, `runsc run` with `--overlay2=root:memory`
//! - rvisor: `rvisor-warden --rootfs <root> --run <argv0> -- <argv1..>`
//!
//! The `tty` row runs the command on a pty from `script(1)` and stops the clock at the first prompt.
//! `busybox sh -c true` runs on both roots: the difference is the cost of the root's size, which for
//! rvisor is `--rootfs` copying the directory into memory at start.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::drain::{ChildGuard, escape_json, percentile, write_atomic};
use crate::runtime::{MetricCell, probe_runsc_version, resolve_runsc_bin, run_cmd_capture};

const GUEST_ENV: [(&str, &str); 3] = [
    ("TERM", "xterm-256color"),
    ("HOME", "/root"),
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
];
const BUSYBOX_APPLETS: [&str; 6] = ["sh", "true", "mkdir", "tar", "rm", "echo"];
const RUN_TIMEOUT: Duration = Duration::from_secs(60);
/// Ubuntu's `/root/.bashrc` prompt for root ends in `# `.
const PROMPT_END: &[u8] = b"# ";
pub const COLUMNS: [&str; 3] = ["native", "runsc", "rvisor"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Root {
    Busybox,
    Ubuntu,
}

struct Workload {
    name: &'static str,
    root: Root,
    argv: &'static [&'static str],
    tty: bool,
}

const WORKLOADS: [Workload; 7] = [
    Workload {
        name: "bash -lc true (Ubuntu root)",
        root: Root::Ubuntu,
        argv: &["/bin/bash", "-lc", "true"],
        tty: false,
    },
    Workload {
        name: "busybox sh -c true",
        root: Root::Busybox,
        argv: &["/bin/busybox", "sh", "-c", "true"],
        tty: false,
    },
    Workload {
        name: "busybox sh -c true (Ubuntu root)",
        root: Root::Ubuntu,
        argv: &["/bin/busybox", "sh", "-c", "true"],
        tty: false,
    },
    Workload {
        name: "process churn (200 x /bin/true)",
        root: Root::Busybox,
        argv: &[
            "/bin/sh",
            "-c",
            "i=0; while [ $i -lt 200 ]; do /bin/true; i=$((i+1)); done",
        ],
        tty: false,
    },
    Workload {
        name: "file tree (3000 files: create, tar, rm)",
        root: Root::Busybox,
        argv: &[
            "/bin/sh",
            "-c",
            "mkdir /tmp/w && cd /tmp/w && i=0 && while [ $i -lt 3000 ]; do echo x > f$i; i=$((i+1)); done && cd / && tar -cf /tmp/w.tar -C /tmp w && rm -rf /tmp/w /tmp/w.tar",
        ],
        tty: false,
    },
    Workload {
        name: "glibc /usr/bin/true (dynamic)",
        root: Root::Ubuntu,
        argv: &["/usr/bin/true"],
        tty: false,
    },
    Workload {
        name: "bash to first prompt (pty)",
        root: Root::Ubuntu,
        argv: &["/bin/bash"],
        tty: true,
    },
];

#[derive(Clone, Debug)]
pub struct WorkloadBenchConfig {
    pub iters: usize,
    /// Static `busybox` copied into a fresh root for the busybox rows.
    pub busybox: PathBuf,
    /// Ubuntu root directory (`cargo xtask fixtures --ubuntu`), copied once per run, with `busybox`
    /// added as `/usr/bin/busybox`.
    pub ubuntu_rootfs: Option<PathBuf>,
    pub runsc_bin: Option<PathBuf>,
    pub runsc_platform: String,
    pub skip_runsc: bool,
    pub warden_bin: Option<PathBuf>,
}

impl Default for WorkloadBenchConfig {
    fn default() -> Self {
        let arch = std::env::consts::ARCH;
        Self {
            iters: 10,
            busybox: PathBuf::from(format!("target/fixtures/{arch}-linux-musl/busybox")),
            ubuntu_rootfs: Some(PathBuf::from(format!(
                "target/fixtures/{arch}-linux-gnu/ubuntu-rootfs"
            ))),
            runsc_bin: None,
            runsc_platform: "systrap".to_owned(),
            skip_runsc: false,
            warden_bin: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkloadRow {
    pub name: &'static str,
    pub cells: [MetricCell; 3],
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkloadReport {
    pub binary_version: String,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub loadavg_start: String,
    pub loadavg_end: String,
    pub iters: usize,
    pub runsc: String,
    pub rows: Vec<WorkloadRow>,
}

impl WorkloadReport {
    pub fn format_table(&self) -> String {
        let mut out = format!(
            "=== rvisor real-workload rows (native | runsc | rvisor) ===\n\
             host: linux/{} ({} CPUs) | binary_version: {} | loadavg start {} end {} | {} runs per cell, p50 (min-max) ms\n\
             runsc: {}\n\n\
             | Workload | native | runsc | rvisor |\n|---|---|---|---|\n",
            self.host_arch,
            self.host_cpus,
            self.binary_version,
            self.loadavg_start,
            self.loadavg_end,
            self.iters,
            self.runsc
        );
        for row in &self.rows {
            out.push_str(&format!("| {} |", row.name));
            for cell in &row.cells {
                out.push_str(&format!(" {} |", cell.display()));
            }
            out.push('\n');
        }
        out
    }

    pub fn format_json(&self) -> String {
        let rows: Vec<String> = self
            .rows
            .iter()
            .map(|row| {
                let cells: Vec<String> = COLUMNS
                    .iter()
                    .zip(&row.cells)
                    .map(|(col, cell)| format!("\"{col}\":{}", cell.json_value()))
                    .collect();
                format!("\"{}\":{{{}}}", escape_json(row.name), cells.join(","))
            })
            .collect();
        format!(
            "{{\"scoreboard\":\"workloads\",\"binary_version\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"loadavg_start\":\"{}\",\"loadavg_end\":\"{}\",\"iters\":{},\"runsc\":\"{}\",\"rows\":{{{}}}}}",
            escape_json(&self.binary_version),
            self.host_arch,
            self.host_cpus,
            escape_json(&self.loadavg_start),
            escape_json(&self.loadavg_end),
            self.iters,
            escape_json(&self.runsc),
            rows.join(",")
        )
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rvisor-workloads-{}-{n}", std::process::id()));
        fs::create_dir(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

enum Runner {
    Native,
    Runsc { bin: PathBuf, state: PathBuf },
    Rvisor(PathBuf),
}

pub fn run_workloads(cfg: &WorkloadBenchConfig) -> Result<WorkloadReport, String> {
    if cfg.iters == 0 {
        return Err("--iters must be >= 1".into());
    }
    let loadavg_start = loadavg();
    let tmp = TempDir::new()?;
    // One copy of each root per column, so one runtime's writes never reach another's runs.
    let roots = COLUMNS.map(|col| {
        let dir = tmp.0.join(col);
        let busybox = make_busybox_root(&cfg.busybox, &dir.join("busybox-root"));
        let ubuntu = make_ubuntu_root(cfg, &dir.join("ubuntu-root"));
        (busybox, ubuntu)
    });

    let (runsc, runsc_label) = match resolve_runsc_bin(cfg.runsc_bin.as_deref()) {
        _ if cfg.skip_runsc => (Err("skipped via --skip-runsc".to_owned()), "skipped".into()),
        Some(bin) => {
            let state = tmp.0.join("runsc-state");
            fs::create_dir(&state).map_err(|e| format!("failed to create runsc state: {e}"))?;
            let label = format!(
                "{}, --platform={} --rootless --ignore-cgroups --network=none --overlay2=root:memory",
                probe_runsc_version(&bin).unwrap_or_else(|| "unknown release".into()),
                cfg.runsc_platform
            );
            (Ok(Runner::Runsc { bin, state }), label)
        }
        None => (
            Err("runsc not found in PATH".to_owned()),
            "not found".into(),
        ),
    };
    let rvisor = match &cfg.warden_bin {
        Some(bin) if bin.is_file() => Ok(Runner::Rvisor(bin.clone())),
        Some(bin) => Err(format!("warden binary not found at {}", bin.display())),
        None => Err("rvisor-warden not supplied (pass --warden-bin <path>)".to_owned()),
    };
    let runners = [Ok(Runner::Native), runsc, rvisor];

    let mut rows = Vec::new();
    for (wi, w) in WORKLOADS.iter().enumerate() {
        let mut cells = Vec::new();
        for (runner, (busybox, ubuntu)) in runners.iter().zip(&roots) {
            let root = match w.root {
                Root::Busybox => busybox,
                Root::Ubuntu => ubuntu,
            };
            cells.push(match (runner, root) {
                (Err(reason), _) | (_, Err(reason)) => MetricCell::empty(reason.clone()),
                (Ok(runner), Ok(root)) => {
                    measure(runner, cfg, w, root, &tmp.0.join(format!("bundle-{wi}")))
                }
            });
        }
        let cells: [MetricCell; 3] = cells.try_into().expect("one cell per column");
        rows.push(WorkloadRow {
            name: w.name,
            cells,
        });
    }
    Ok(WorkloadReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_arch: std::env::consts::ARCH,
        host_cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
        loadavg_start,
        loadavg_end: loadavg(),
        iters: cfg.iters,
        runsc: runsc_label,
        rows,
    })
}

fn measure(
    runner: &Runner,
    cfg: &WorkloadBenchConfig,
    w: &Workload,
    root: &Path,
    bundle: &Path,
) -> MetricCell {
    if let Runner::Runsc { .. } = runner
        && let Err(e) = write_bundle(bundle, root, w)
    {
        return MetricCell::empty(e);
    }
    let mut samples = Vec::with_capacity(cfg.iters);
    for i in 0..=cfg.iters {
        let res = if w.tty {
            run_to_prompt(command(runner, cfg, w, root, bundle))
        } else {
            run_cmd_capture(command(runner, cfg, w, root, bundle), RUN_TIMEOUT).map(|(_, d)| d)
        };
        match res {
            Ok(d) if i > 0 => samples.push(d.as_secs_f64() * 1000.0),
            Ok(_) => {}
            Err(e) => return MetricCell::empty(e.replace('\n', " ")),
        }
    }
    samples.sort_by(f64::total_cmp);
    MetricCell::measured(
        percentile(&samples, 50.0),
        "ms",
        Some(format!(
            "{:.2}-{:.2}",
            samples[0],
            samples[samples.len() - 1]
        )),
    )
}

fn command(
    runner: &Runner,
    cfg: &WorkloadBenchConfig,
    w: &Workload,
    root: &Path,
    bundle: &Path,
) -> Command {
    let mut cmd = match runner {
        Runner::Native => {
            let mut cmd = Command::new("unshare");
            cmd.arg("-Ur").arg(format!("--root={}", root.display()));
            cmd.args(w.argv);
            cmd
        }
        Runner::Runsc { bin, state } => {
            static ID: AtomicU64 = AtomicU64::new(0);
            let id = format!(
                "wl-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            );
            let mut cmd = Command::new(bin);
            cmd.arg(format!("--root={}", state.display()))
                .arg(format!("--platform={}", cfg.runsc_platform))
                .args([
                    "--rootless",
                    "--ignore-cgroups",
                    "--network=none",
                    "--overlay2=root:memory",
                    "run",
                    "--bundle",
                ])
                .arg(bundle)
                .arg(id);
            cmd
        }
        Runner::Rvisor(bin) => {
            let mut cmd = Command::new(bin);
            if w.tty {
                cmd.arg("--tty");
            }
            cmd.arg("--rootfs")
                .arg(root)
                .arg("--run")
                .arg(w.argv[0])
                .arg("--")
                .args(&w.argv[1..]);
            cmd
        }
    };
    cmd.env_clear().envs(GUEST_ENV);
    cmd
}

/// Runs `cmd` on a pty from `script(1)`; returns the time from spawn to the first output that
/// ends in the prompt, then types `exit` and requires a clean exit.
fn run_to_prompt(cmd: Command) -> Result<Duration, String> {
    let line: Vec<String> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|a| shell_quote(&a.to_string_lossy()))
        .collect();
    let mut script = Command::new("script");
    script
        .args(["-qec", &line.join(" "), "/dev/null"])
        .env_clear()
        .envs(GUEST_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let mut guard = ChildGuard::new(script.spawn().map_err(|e| format!("spawn script: {e}"))?);
    let mut stdout = guard.inner_mut().stdout.take().expect("stdout was piped");
    let mut stderr = guard.inner_mut().stderr.take().expect("stderr was piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let stderr = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let deadline = start + RUN_TIMEOUT;
    let mut seen = Vec::new();
    let at_prompt = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => {
                seen.extend_from_slice(&chunk);
                if seen.ends_with(PROMPT_END) {
                    break start.elapsed();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let status = match wait_until(&mut guard, deadline)? {
                    Some(status) => status.to_string(),
                    None => "no exit status".to_owned(),
                };
                return Err(format!(
                    "exited ({status}) before a prompt: {} {}",
                    stderr.join().unwrap_or_default().trim(),
                    output_excerpt(&seen, false)
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                guard.kill_and_wait();
                return Err(format!(
                    "no prompt within {RUN_TIMEOUT:?}: {}",
                    output_excerpt(&seen, true)
                ));
            }
        }
    };
    let mut stdin = guard.inner_mut().stdin.take().expect("stdin was piped");
    stdin
        .write_all(b"exit\n")
        .map_err(|e| format!("write exit: {e}"))?;
    match wait_until(&mut guard, deadline)? {
        Some(status) if status.success() => Ok(at_prompt),
        Some(status) => Err(format!("exited with {status} after exit")),
        None => Err(format!("did not exit within {RUN_TIMEOUT:?} after `exit`")),
    }
}

/// Reaps the child by `deadline`, or kills it and returns `None`.
fn wait_until(guard: &mut ChildGuard, deadline: Instant) -> Result<Option<ExitStatus>, String> {
    while Instant::now() < deadline {
        if let Some(status) = guard
            .inner_mut()
            .try_wait()
            .map_err(|e| format!("wait: {e}"))?
        {
            guard.mark_reaped();
            return Ok(Some(status));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    guard.kill_and_wait();
    Ok(None)
}

/// 300 bytes of pty output for an error cell (the first ones, or the last with `tail`), with the
/// host's name removed (a native prompt carries it).
fn output_excerpt(seen: &[u8], tail: bool) -> String {
    let part = if tail {
        &seen[seen.len().saturating_sub(300)..]
    } else {
        &seen[..seen.len().min(300)]
    };
    let text = String::from_utf8_lossy(part).into_owned();
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    match host.trim() {
        "" => text,
        host => text.replace(host, "<host>"),
    }
    .trim()
    .escape_debug()
    .to_string()
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn write_bundle(bundle: &Path, root: &Path, w: &Workload) -> Result<(), String> {
    let json_list = |items: Vec<String>| {
        items
            .iter()
            .map(|s| format!("\"{}\"", escape_json(s)))
            .collect::<Vec<_>>()
            .join(",")
    };
    let args = json_list(w.argv.iter().map(|s| (*s).to_owned()).collect());
    let env = json_list(GUEST_ENV.iter().map(|(k, v)| format!("{k}={v}")).collect());
    let config = format!(
        "{{\"ociVersion\":\"1.0.0\",\"process\":{{\"terminal\":{},\"user\":{{\"uid\":0,\"gid\":0}},\"args\":[{args}],\"env\":[{env}],\"cwd\":\"/\"}},\
         \"root\":{{\"path\":\"{}\",\"readonly\":false}},\"hostname\":\"sandbox\",\
         \"mounts\":[{{\"destination\":\"/proc\",\"type\":\"proc\",\"source\":\"proc\"}}],\
         \"linux\":{{\"namespaces\":[{{\"type\":\"pid\"}},{{\"type\":\"ipc\"}},{{\"type\":\"uts\"}},{{\"type\":\"mount\"}}]}}}}\n",
        w.tty,
        escape_json(&root.display().to_string()),
    );
    fs::create_dir_all(bundle)
        .and_then(|()| fs::write(bundle.join("config.json"), config))
        .map_err(|e| format!("failed to write runsc bundle: {e}"))
}

fn make_busybox_root(busybox: &Path, root: &Path) -> Result<PathBuf, String> {
    let fail = |e: std::io::Error| format!("failed to build busybox root: {e}");
    if !busybox.is_file() {
        return Err(format!(
            "busybox not found at {} (cargo xtask fixtures)",
            busybox.display()
        ));
    }
    for dir in ["bin", "tmp", "proc", "dev"] {
        fs::create_dir_all(root.join(dir)).map_err(fail)?;
    }
    fs::copy(busybox, root.join("bin/busybox")).map_err(fail)?;
    for applet in BUSYBOX_APPLETS {
        std::os::unix::fs::symlink("busybox", root.join("bin").join(applet)).map_err(fail)?;
    }
    fs::canonicalize(root).map_err(fail)
}

/// A copy of `--ubuntu-rootfs`, with busybox added as `/usr/bin/busybox` when there is one.
fn make_ubuntu_root(cfg: &WorkloadBenchConfig, root: &Path) -> Result<PathBuf, String> {
    let src = match &cfg.ubuntu_rootfs {
        Some(src) if src.is_dir() => src,
        Some(src) => {
            return Err(format!(
                "{} not found (cargo xtask fixtures --ubuntu)",
                src.display()
            ));
        }
        None => return Err("no --ubuntu-rootfs".to_owned()),
    };
    if let Some(parent) = root.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    copy_tree(src, root)?;
    if cfg.busybox.is_file() {
        fs::copy(&cfg.busybox, root.join("usr/bin/busybox"))
            .map_err(|e| format!("failed to add busybox to the Ubuntu root: {e}"))?;
    }
    Ok(root.to_path_buf())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    run_cmd_capture(
        {
            let mut cmd = Command::new("cp");
            cmd.arg("-a").arg(src).arg(dst);
            cmd
        },
        Duration::from_secs(300),
    )
    .map(drop)
    .map_err(|e| format!("cp -a {}: {e}", src.display()))
}

fn loadavg() -> String {
    fs::read_to_string("/proc/loadavg")
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|_| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_survives_single_quotes() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn bundle_carries_argv_env_root_and_terminal() {
        let tmp = TempDir::new().unwrap();
        let w = &WORKLOADS[6];
        write_bundle(&tmp.0.join("b"), Path::new("/r\"oot"), w).unwrap();
        let config = fs::read_to_string(tmp.0.join("b/config.json")).unwrap();
        assert!(config.contains("\"terminal\":true"));
        assert!(config.contains("\"args\":[\"/bin/bash\"]"));
        assert!(config.contains("\"TERM=xterm-256color\""));
        assert!(config.contains("\"path\":\"/r\\\"oot\""));
    }

    #[test]
    fn output_excerpt_hides_the_host_name() {
        let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let host = host.trim();
        if host.is_empty() {
            return;
        }
        let tail = output_excerpt(format!("root@{host}:/$ ").as_bytes(), true);
        assert!(!tail.contains(host), "{tail}");
        assert!(tail.contains("root@<host>"), "{tail}");
    }

    #[test]
    fn missing_inputs_give_empty_cells_with_reasons() {
        let tmp = TempDir::new().unwrap();
        let cfg = WorkloadBenchConfig {
            iters: 1,
            busybox: tmp.0.join("no-busybox"),
            ubuntu_rootfs: Some(tmp.0.join("missing")),
            skip_runsc: true,
            ..WorkloadBenchConfig::default()
        };
        let report = run_workloads(&cfg).unwrap();
        assert!(
            matches!(&report.rows[1].cells[0], MetricCell::Empty { reason } if reason.contains("busybox not found"))
        );
        let ubuntu = &report.rows[0].cells;
        assert!(
            matches!(&ubuntu[0], MetricCell::Empty { reason } if reason.contains("fixtures --ubuntu"))
        );
        assert!(
            matches!(&ubuntu[1], MetricCell::Empty { reason } if reason.contains("skip-runsc"))
        );
        assert!(
            matches!(&ubuntu[2], MetricCell::Empty { reason } if reason.contains("--warden-bin"))
        );
        assert!(
            report
                .format_json()
                .contains("\"bash to first prompt (pty)\":{\"native\"")
        );
    }
}
