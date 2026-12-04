//! Safe SSH/SCP invocation, strict target validation, POSIX quoting, and remote host probing.

use std::path::Path;
use std::process::Command;

use crate::release::normalize_arch;
use crate::worker_join::SuperviseMode;

/// Remote shell snippet executed by `rvisor admin fleet probe` to inspect hardware & init system.
pub const PROBE_REMOTE_CMD: &str = "printf 'arch=%s\\ncpus=%s\\nram_mib=%s\\nhas_kvm=%s\\ngpu_count=%s\\nhas_systemd=%s\\nprivate_ip=%s\\n' \
\"$(uname -m)\" \
\"$(nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)\" \
\"$(awk '/^MemTotal:/ {printf \"%d\", $2/1024}' /proc/meminfo 2>/dev/null || echo 0)\" \
\"$([ -e /dev/kvm ] && echo true || echo false)\" \
\"$(ls /dev/nvidia[0-9]* 2>/dev/null | wc -l | tr -d ' ')\" \
\"$([ -d /run/systemd/system ] && echo true || echo false)\" \
\"$(hostname -I 2>/dev/null | awk '{print $1}')\"";

/// Validated `[user@]host[:port]` SSH target (safe against option and shell injection).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SshTarget {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

impl SshTarget {
    /// Parse `[ssh://][user@]host[:port]`, rejecting leading `-` and shell metacharacters.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let stripped = trimmed.strip_prefix("ssh://").unwrap_or(trimmed);
        if stripped.is_empty() {
            return Err("SSH target must not be empty".to_owned());
        }
        if stripped.contains('/') {
            return Err(format!("invalid SSH target `{raw}`: unexpected `/`"));
        }

        let (user, host_port) = match stripped.split_once('@') {
            Some((u, hp)) => {
                validate_ssh_token(u, "SSH username")?;
                (Some(u.to_owned()), hp)
            }
            None => (None, stripped),
        };

        let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
            // Bracketed IPv6 literal: [::1]:2222 or [::1]
            let Some((h, after)) = rest.split_once(']') else {
                return Err(format!("invalid SSH target `{raw}`: unclosed `[`"));
            };
            validate_ssh_host(h)?;
            if after.is_empty() {
                (h.to_owned(), None)
            } else if let Some(p_str) = after.strip_prefix(':') {
                (h.to_owned(), Some(parse_ssh_port(p_str, raw)?))
            } else {
                return Err(format!("invalid SSH target `{raw}`: unexpected `{after}`"));
            }
        } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
            if h.contains(':') {
                // Unbracketed IPv6 without port.
                validate_ssh_host(host_port)?;
                (host_port.to_owned(), None)
            } else {
                validate_ssh_host(h)?;
                (h.to_owned(), Some(parse_ssh_port(p_str, raw)?))
            }
        } else {
            validate_ssh_host(host_port)?;
            (host_port.to_owned(), None)
        };

        Ok(Self { user, host, port })
    }

    /// Format as `[user@]host` for the `ssh` destination argument.
    pub fn destination(&self) -> String {
        match self.user.as_deref() {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// Canonical `[user@]host[:port]` representation.
    pub fn to_canonical_string(&self) -> String {
        let base = if self.host.contains(':') {
            match self.user.as_deref() {
                Some(u) => format!("{u}@[{}]", self.host),
                None => format!("[{}]", self.host),
            }
        } else {
            self.destination()
        };
        match self.port {
            Some(p) => format!("{base}:{p}"),
            None => base,
        }
    }
}

/// Safely wrap `arg` in POSIX single quotes (`'...'`, escaping embedded `'` as `'\''`).
pub fn shell_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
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

/// Hardware & network attributes discovered by probing a remote host over SSH.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbedHost {
    pub ssh: String,
    pub arch: String,
    pub cpu_cores: u32,
    pub ram_mib: u64,
    pub has_kvm: bool,
    pub gpu_count: u32,
    pub has_systemd: bool,
    pub private_ip: Option<String>,
}

/// Parse `key=value` output emitted by [`PROBE_REMOTE_CMD`].
pub fn parse_probe_output(ssh: &str, output: &str) -> Result<ProbedHost, String> {
    let mut arch: Option<String> = None;
    let mut cpu_cores: u32 = 1;
    let mut ram_mib: u64 = 0;
    let mut has_kvm = false;
    let mut gpu_count: u32 = 0;
    let mut has_systemd = false;
    let mut private_ip: Option<String> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "arch" => {
                arch = Some(normalize_arch(v)?.to_owned());
            }
            "cpus" => {
                cpu_cores = v
                    .parse::<u32>()
                    .map_err(|_| format!("invalid probed cpus `{v}`"))?;
            }
            "ram_mib" => {
                ram_mib = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid probed ram_mib `{v}`"))?;
            }
            "has_kvm" => has_kvm = v == "true" || v == "1",
            "gpu_count" => {
                gpu_count = v
                    .parse::<u32>()
                    .map_err(|_| format!("invalid probed gpu_count `{v}`"))?;
            }
            "has_systemd" => has_systemd = v == "true" || v == "1",
            "private_ip" if !v.is_empty() => {
                private_ip = Some(v.to_owned());
            }
            _ => {}
        }
    }

    let arch = arch.ok_or_else(|| format!("remote probe for `{ssh}` did not report `arch`"))?;
    Ok(ProbedHost {
        ssh: ssh.to_owned(),
        arch,
        cpu_cores,
        ram_mib,
        has_kvm,
        gpu_count,
        has_systemd,
        private_ip,
    })
}

/// Build the remote download + SHA-256 verification + install command for `onboard-ssh`.
///
/// Passes ONLY a short-lived presigned URL, expected SHA-256 digest, and Ed25519 public key —
/// never AWS/S3 credentials. Validates `filename` as a plain basename.
pub fn build_onboard_install_cmd(
    presigned_url: &str,
    expected_sha256: &str,
    expected_pubkey_b64: &str,
    filename: &str,
) -> Result<String, String> {
    crate::release::validate_path_segment(filename, "install filename")?;
    let q_url = shell_quote(presigned_url);
    let q_sha = shell_quote(expected_sha256);
    let q_pub = shell_quote(expected_pubkey_b64);
    let q_file = shell_quote(filename);
    Ok(format!(
        "set -eu; \
         TMPDIR=$(mktemp -d); trap 'rm -rf \"$TMPDIR\"' EXIT; \
         curl -fsSL {q_url} -o \"$TMPDIR\"/{q_file}; \
         printf '%s  %s\\n' {q_sha} \"$TMPDIR\"/{q_file} | sha256sum -c -; \
         printf '%s\\n' {q_pub} > /etc/rvisor/release-signing.pub 2>/dev/null || true; \
         install -m 0755 \"$TMPDIR\"/{q_file} /usr/local/bin/{q_file}"
    ))
}

/// Build the remote `rvisor worker join` command executed over SSH after binary installation.
///
/// Uses `--join-token-stdin` so the join token is delivered over SSH stdin and never appears in
/// remote `/proc/<pid>/cmdline`, `ps`, or audit logs.
pub fn build_worker_join_cmd(
    api_internal_url: &str,
    region: &str,
    spot: bool,
    supervise: SuperviseMode,
    private_addr: Option<&str>,
    advertise_addr: Option<&str>,
) -> String {
    let mut parts = vec![
        "rvisor".to_owned(),
        "worker".to_owned(),
        "join".to_owned(),
        "--api-internal-url".to_owned(),
        shell_quote(api_internal_url),
        "--join-token-stdin".to_owned(),
        "--region".to_owned(),
        shell_quote(region),
        "--supervise".to_owned(),
        shell_quote(supervise.as_str()),
    ];
    if spot {
        parts.push("--spot".to_owned());
    }
    if let Some(addr) = private_addr {
        parts.push("--private-addr".to_owned());
        parts.push(shell_quote(addr));
    }
    if let Some(addr) = advertise_addr {
        parts.push("--advertise-addr".to_owned());
        parts.push(shell_quote(addr));
    }
    parts.join(" ")
}

/// Build the remote `rvisor worker join` command targeting a live SVID enrollment server (`--enroll-url`).
///
/// Uses `--join-token-stdin` so the minted join token is delivered over SSH stdin and never appears
/// in remote `/proc/<pid>/cmdline`, `ps`, or audit logs.
pub fn build_worker_join_enroll_cmd(
    enroll_url: &str,
    region: &str,
    spot: bool,
    supervise: SuperviseMode,
    private_addr: Option<&str>,
    advertise_addr: Option<&str>,
) -> String {
    let mut parts = vec![
        "rvisor".to_owned(),
        "worker".to_owned(),
        "join".to_owned(),
        "--enroll-url".to_owned(),
        shell_quote(enroll_url),
        "--join-token-stdin".to_owned(),
        "--region".to_owned(),
        shell_quote(region),
        "--supervise".to_owned(),
        shell_quote(supervise.as_str()),
    ];
    if spot {
        parts.push("--spot".to_owned());
    }
    if let Some(addr) = private_addr {
        parts.push("--private-addr".to_owned());
        parts.push(shell_quote(addr));
    }
    if let Some(addr) = advertise_addr {
        parts.push("--advertise-addr".to_owned());
        parts.push(shell_quote(addr));
    }
    parts.join(" ")
}

/// Native `ssh`/`scp` runner using multiplexed control sockets inside a private temporary directory.
pub struct SshRunner {
    control_dir: tempfile::TempDir,
}

impl SshRunner {
    /// Create a new runner backed by a fresh private `ControlPath` temporary directory.
    pub fn new() -> Result<Self, String> {
        let control_dir = tempfile::tempdir()
            .map_err(|e| format!("failed to create SSH control socket dir: {e}"))?;
        Ok(Self { control_dir })
    }

    fn control_path_option(&self) -> String {
        format!(
            "ControlPath={}/cm-%r@%h:%p",
            self.control_dir.path().display()
        )
    }

    /// Build argument vector for `ssh` (useful for tests and dry-run previews).
    pub fn ssh_args(&self, target: &SshTarget, remote_cmd: &str) -> Vec<String> {
        let mut args = vec![
            "-o".to_owned(),
            "BatchMode=yes".to_owned(),
            "-o".to_owned(),
            "StrictHostKeyChecking=accept-new".to_owned(),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            "ControlPersist=60s".to_owned(),
            "-o".to_owned(),
            self.control_path_option(),
        ];
        if let Some(port) = target.port {
            args.push("-p".to_owned());
            args.push(port.to_string());
        }
        args.push("--".to_owned());
        args.push(target.destination());
        args.push(remote_cmd.to_owned());
        args
    }

    /// Build argument vector for `scp`.
    pub fn scp_args(
        &self,
        target: &SshTarget,
        local_path: &Path,
        remote_path: &str,
    ) -> Vec<String> {
        let mut args = vec![
            "-o".to_owned(),
            "BatchMode=yes".to_owned(),
            "-o".to_owned(),
            "StrictHostKeyChecking=accept-new".to_owned(),
            "-o".to_owned(),
            "ControlMaster=auto".to_owned(),
            "-o".to_owned(),
            "ControlPersist=60s".to_owned(),
            "-o".to_owned(),
            self.control_path_option(),
        ];
        if let Some(port) = target.port {
            args.push("-P".to_owned());
            args.push(port.to_string());
        }
        args.push("--".to_owned());
        args.push(local_path.display().to_string());
        args.push(format!("{}:{remote_path}", target.destination()));
        args
    }

    /// Execute `remote_cmd` on `target` via native `ssh`, returning stdout on exit 0.
    pub fn exec(&self, target: &SshTarget, remote_cmd: &str) -> Result<String, String> {
        let args = self.ssh_args(target, remote_cmd);
        let output = Command::new("ssh")
            .args(&args)
            .output()
            .map_err(|e| format!("failed to spawn `ssh` for `{}`: {e}", target.destination()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "ssh `{}` failed ({}): {}",
                target.destination(),
                output.status,
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Execute `remote_cmd` on `target` via native `ssh`, piping `stdin_bytes` to stdin.
    ///
    /// Used to transmit short-lived join tokens without exposing them in remote argv/`ps`.
    pub fn exec_with_stdin(
        &self,
        target: &SshTarget,
        remote_cmd: &str,
        stdin_bytes: &[u8],
    ) -> Result<String, String> {
        use std::io::Write;
        use std::process::Stdio;

        let args = self.ssh_args(target, remote_cmd);
        let mut child = Command::new("ssh")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn `ssh` for `{}`: {e}", target.destination()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_bytes).map_err(|e| {
                format!(
                    "failed to write stdin to `ssh` for `{}`: {e}",
                    target.destination()
                )
            })?;
        }
        let output = child.wait_with_output().map_err(|e| {
            format!(
                "failed to wait on `ssh` for `{}`: {e}",
                target.destination()
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "ssh `{}` failed ({}): {}",
                target.destination(),
                output.status,
                stderr.trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Probe hardware and init-system facts on a remote host.
    pub fn probe_host(&self, target: &SshTarget) -> Result<ProbedHost, String> {
        let stdout = self.exec(target, PROBE_REMOTE_CMD)?;
        parse_probe_output(&target.to_canonical_string(), &stdout)
    }
}

fn validate_ssh_token(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if val.starts_with('-') {
        return Err(format!(
            "invalid {label} `{val}`: leading `-` is rejected to prevent SSH option injection"
        ));
    }
    if !val
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(format!(
            "invalid {label} `{val}`: contains disallowed characters"
        ));
    }
    Ok(())
}

fn validate_ssh_host(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("SSH host must not be empty".to_owned());
    }
    if host.starts_with('-') {
        return Err(format!(
            "invalid SSH host `{host}`: leading `-` is rejected to prevent SSH option injection"
        ));
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
    {
        return Err(format!(
            "invalid SSH host `{host}`: contains disallowed characters"
        ));
    }
    Ok(())
}

fn parse_ssh_port(raw: &str, full: &str) -> Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| format!("invalid SSH port `{raw}` in `{full}`"))?;
    if port == 0 {
        return Err(format!("invalid SSH port `0` in `{full}`"));
    }
    Ok(port)
}
