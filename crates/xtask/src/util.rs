//! Shared constants, command execution with OOM diagnostics, hashing, and CLI helpers.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// Mirrors `rvisor_protocol::BINARY_VERSION_TAG` so `xtask` stays dependency-free for instant
/// bootstrap; drift against `crates/rvisor-protocol/src/lib.rs` is caught by `verify_repo_policies`
/// and unit tests.
pub(crate) const BINARY_VERSION_TAG: &str = "v1";

pub(crate) const DEV_IMAGE_TAG: &str = "rvisor-dev:arm64";
pub(crate) const DEV_DOCKERFILE: &str = "docker/dev.Dockerfile";

pub(crate) fn flag_value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let prefix = format!("{name}=");
    let mut last: Option<&'a str> = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            if let Some(val) = args.get(i + 1) {
                last = Some(val.as_str());
                i += 2;
                continue;
            }
        } else if let Some(val) = args[i].strip_prefix(&prefix) {
            last = Some(val);
        }
        i += 1;
    }
    last
}

pub(crate) fn shell_escape(arg: &str) -> String {
    let mut out = String::from("'");
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub(crate) fn unique_tmp_path(dst: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("fixture");
    dst.with_file_name(format!(".{name}.tmp-{}-{n}", std::process::id()))
}

pub(crate) fn sha256_file(path: &Path) -> Result<String, String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .or_else(|_| {
            Command::new("shasum")
                .args(["-a", "256"])
                .arg(path)
                .output()
        })
        .map_err(|e| format!("failed to spawn sha256sum or shasum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(hex) if out.status.success() => Ok(hex.to_owned()),
        _ => Err(format!("failed to hash {}", path.display())),
    }
}

pub(crate) fn sha256_bytes(bytes: &[u8]) -> Result<String, String> {
    let run = |prog: &str, args: &[&str]| -> std::io::Result<std::process::Output> {
        let mut child = Command::new(prog)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let write_res = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(bytes)
        } else {
            Ok(())
        };
        // Reap the child on every path, including when writing to stdin fails.
        let output_res = child.wait_with_output();
        write_res?;
        output_res
    };
    let out = run("sha256sum", &[])
        .or_else(|_| run("shasum", &["-a", "256"]))
        .map_err(|e| format!("failed to spawn sha256sum or shasum: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match text.split_whitespace().next() {
        Some(hex) if out.status.success() => Ok(hex.to_owned()),
        _ => Err("failed to hash input bytes".to_owned()),
    }
}

pub(crate) fn installed_rust_targets() -> Vec<String> {
    let Ok(output) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

pub(crate) fn ensure_dev_image(root: &Path, force_rebuild: bool) -> Result<(), String> {
    if !force_rebuild {
        let inspect = Command::new("docker")
            .args(["image", "inspect", DEV_IMAGE_TAG])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("failed to run docker: {e}"))?;
        if inspect.success() {
            return Ok(());
        }
    }

    println!("==> Building arm64 Linux dev container image `{DEV_IMAGE_TAG}`");
    let mut build = Command::new("docker");
    build.current_dir(root).args([
        "build",
        "--platform",
        "linux/arm64",
        "-t",
        DEV_IMAGE_TAG,
        "-f",
        DEV_DOCKERFILE,
        ".",
    ]);
    run_checked(&mut build, "docker build dev container")
}

/// Detect whether a failed command or its stderr output indicates an OOM kill
/// (Linux OOM killer sending `SIGKILL` -> container exit 137 or rustc `signal: 9`).
pub(crate) fn looks_like_oom(status: ExitStatus, stderr_tail: &str) -> bool {
    if status.code() == Some(137) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal() == Some(9) {
            return true;
        }
    }
    stderr_tail_indicates_oom(stderr_tail)
}

pub(crate) fn stderr_tail_indicates_oom(stderr_tail: &str) -> bool {
    const MARKERS: &[&str] = &[
        "signal: 9, SIGKILL",
        "signal: 9 (SIGKILL)",
        "SIGKILL: kill",
        "exit status: 137",
        "Cannot allocate memory",
        "memory allocation of",
        "Killed\n",
    ];
    if MARKERS.iter().any(|m| stderr_tail.contains(m)) {
        return true;
    }
    stderr_tail
        .lines()
        .any(|line| line.trim() == "Killed" || line.contains("out of memory"))
}

pub(crate) fn run_checked(cmd: &mut Command, label: &str) -> Result<(), String> {
    cmd.stdout(Stdio::inherit()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{label}`: {e}"))?;

    let stderr_pipe = child.stderr.take().expect("stderr was piped");
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_bg = Arc::clone(&captured);

    let reader_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stderr_pipe);
        let mut line = String::new();
        let mut stderr_out = std::io::stderr();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let _ = stderr_out.write_all(line.as_bytes());
                    let _ = stderr_out.flush();
                    let mut buf = captured_bg.lock().unwrap();
                    // Keep up to 32 KiB of recent stderr for OOM diagnostics.
                    if buf.len() > 32 * 1024 {
                        let drain_to = buf.len() - 16 * 1024;
                        let cut = buf.ceil_char_boundary(drain_to);
                        buf.drain(..cut);
                    }
                    buf.push_str(&line);
                }
                Err(_) => break,
            }
        }
    });

    let status = child
        .wait()
        .map_err(|e| format!("failed while waiting for `{label}`: {e}"))?;
    let _ = reader_handle.join();

    if status.success() {
        return Ok(());
    }

    let stderr_text = captured.lock().unwrap().clone();
    if looks_like_oom(status, &stderr_text) {
        eprintln!(
            "\n========================================================================\n\
             ERROR: `{label}` was killed for lack of memory (SIGKILL / OOM, {status}).\n\
             A compiler or test process ran out of memory — do not mistake this for a\n\
             logic bug in the code. On macOS, Docker Desktop's Linux VM defaults to\n\
             ~7.7 GiB RAM; check concurrent builds or raise the VM memory limit.\n\
             ========================================================================\n"
        );
        return Err(format!(
            "`{label}` killed for lack of memory (SIGKILL / OOM, {status})"
        ));
    }

    Err(format!("`{label}` failed ({status})"))
}
