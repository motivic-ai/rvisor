//! Supervision modes (`systemd` units with explicit relay CLI flags, detached background
//! supervisor scripts, and live `systemctl` / script startup).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::fleet::shell_quote;
use crate::util::write_file_atomic;

use super::config::WorkerTomlConfig;

/// Default Unix socket path for `rvisor-worker-data`.
pub const DEFAULT_DATA_RELAY_SOCKET: &str = "/run/rvisor/data.sock";
/// Default Unix socket path for `rvisor-worker-pager`.
pub const DEFAULT_PAGER_SOCKET: &str = "/run/rvisor/pager.sock";
/// Default cache directory for `rvisor-worker-pager`.
pub const DEFAULT_PAGER_CACHE_DIR: &str = "/var/lib/rvisor/pager-cache";
/// Environment variable overriding the `systemctl` binary path (used in tests).
pub const ENV_SYSTEMCTL_BIN: &str = "RVISOR_SYSTEMCTL_BIN";

/// How `rvisor-worker` and its companion relays are supervised on a worker host.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum SuperviseMode {
    /// Use `systemd` when `/run/systemd/system` exists, else fall back to background supervisor.
    #[default]
    Auto,
    /// Render and manage `systemd` service units.
    Systemd,
    /// Render a POSIX detached background supervisor script (Vast.ai / Docker / WSL2).
    Background,
}

impl SuperviseMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "systemd" => Ok(Self::Systemd),
            "background" => Ok(Self::Background),
            other => Err(format!(
                "invalid supervise mode `{other}` (expected `auto`, `systemd`, or `background`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Systemd => "systemd",
            Self::Background => "background",
        }
    }

    /// Resolve `Auto` into a concrete mode (`Systemd` or `Background`) using host probe results.
    pub fn resolve(self, has_systemd: bool) -> Self {
        match self {
            Self::Auto => {
                if has_systemd {
                    Self::Systemd
                } else {
                    Self::Background
                }
            }
            concrete => concrete,
        }
    }
}

/// Build the explicit CLI argument vector for `rvisor-worker-data` (never `--config`).
///
/// Matches `crates/rvisor-worker-data/src/daemon/cli.rs`:
/// `--listen unix://<socket_path>` plus optional `--data-addr <addr>`,
/// `--tls-cert <cert>`, `--tls-key <key>`, `--tls-trust-bundle <ca>`,
/// `--tls-trust-domain <domain>`, `--tls-region <region>`.
pub fn data_relay_cli_args(
    cfg: &WorkerTomlConfig,
    socket_path: &Path,
) -> Result<Vec<String>, String> {
    let sock_str = socket_path.display().to_string();
    validate_arg(&sock_str, "data relay socket path")?;
    let mut args = vec!["--listen".to_owned(), format!("unix://{sock_str}")];

    let data_addr = cfg.control_plane.data_addr.trim();
    if !data_addr.is_empty() {
        validate_arg(data_addr, "control_plane.data_addr")?;
        args.push("--data-addr".to_owned());
        args.push(data_addr.to_owned());

        // `rvisor-worker-data` requires all 5 `--tls-*` flags together and only with TCP `--data-addr`.
        if !data_addr.starts_with("unix://") && has_complete_svid_paths(cfg) {
            append_tls_args(&mut args, cfg)?;
        }
    }

    Ok(args)
}

/// Build the explicit CLI argument vector for `rvisor-worker-pager` (never `--config`).
///
/// Matches `crates/rvisor-worker-pager/src/daemon.rs`:
/// `--socket <socket_path> --cache-dir <cache_dir>` plus optional `--volume-addr <addr>`,
/// `--tls-cert <cert>`, `--tls-key <key>`, `--tls-trust-bundle <ca>`,
/// `--tls-trust-domain <domain>`, `--tls-region <region>`.
pub fn pager_cli_args(
    cfg: &WorkerTomlConfig,
    socket_path: &Path,
    cache_dir: &Path,
) -> Result<Vec<String>, String> {
    let sock_str = socket_path.display().to_string();
    let cache_str = cache_dir.display().to_string();
    validate_arg(&sock_str, "pager socket path")?;
    validate_arg(&cache_str, "pager cache_dir")?;

    let mut args = vec![
        "--socket".to_owned(),
        sock_str,
        "--cache-dir".to_owned(),
        cache_str,
    ];

    let volume_addr = cfg.control_plane.volume_addr.trim();
    if !volume_addr.is_empty() {
        validate_arg(volume_addr, "control_plane.volume_addr")?;
        args.push("--volume-addr".to_owned());
        args.push(volume_addr.to_owned());

        if !volume_addr.starts_with("unix://") && has_complete_svid_paths(cfg) {
            append_tls_args(&mut args, cfg)?;
        }
    }

    Ok(args)
}

/// Render the primary `rvisor-worker.service` systemd unit file.
pub fn render_worker_systemd_unit(config_path: &Path, worker_bin: &str) -> Result<String, String> {
    validate_arg(worker_bin, "worker binary path")?;
    let cfg_str = config_path.display().to_string();
    validate_arg(&cfg_str, "worker config path")?;
    let exec_start = format!(
        "{} --config {}",
        systemd_quote_arg(worker_bin),
        systemd_quote_arg(&cfg_str)
    );
    Ok(format!(
        "[Unit]\n\
         Description=rvisor sandbox worker daemon\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=always\n\
         RestartSec=2\n\
         LimitNOFILE=1048576\n\
         LimitNPROC=infinity\n\
         OOMScoreAdjust=-500\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    ))
}

/// Render the `rvisor-worker-data.service` systemd unit with explicit CLI flags (never `--config`).
pub fn render_data_relay_systemd_unit(
    cfg: &WorkerTomlConfig,
    bin_path: &str,
) -> Result<String, String> {
    validate_arg(bin_path, "data relay binary path")?;
    let args = data_relay_cli_args(cfg, Path::new(DEFAULT_DATA_RELAY_SOCKET))?;
    let exec_start = format_systemd_exec_start(bin_path, &args);
    Ok(format!(
        "[Unit]\n\
         Description=rvisor companion relay (rvisor-worker-data)\n\
         After=network-online.target rvisor-worker.service\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=always\n\
         RestartSec=2\n\
         LimitNOFILE=1048576\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    ))
}

/// Render the `rvisor-worker-pager.service` systemd unit with explicit CLI flags (never `--config`).
pub fn render_pager_systemd_unit(cfg: &WorkerTomlConfig, bin_path: &str) -> Result<String, String> {
    validate_arg(bin_path, "pager binary path")?;
    let args = pager_cli_args(
        cfg,
        Path::new(DEFAULT_PAGER_SOCKET),
        Path::new(DEFAULT_PAGER_CACHE_DIR),
    )?;
    let exec_start = format_systemd_exec_start(bin_path, &args);
    Ok(format!(
        "[Unit]\n\
         Description=rvisor companion relay (rvisor-worker-pager)\n\
         After=network-online.target rvisor-worker.service\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=always\n\
         RestartSec=2\n\
         LimitNOFILE=1048576\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    ))
}

/// Render a detached POSIX shell supervisor script (`rvisor-worker-supervise.sh`) for
/// container/VM environments without `systemd` (e.g. Vast.ai, Docker, WSL2).
///
/// Only `rvisor-worker` receives `--config`; companion relays receive their exact explicit CLI flags.
pub fn render_background_supervisor_script(
    config_path: &Path,
    state_dir: &Path,
    cfg: &WorkerTomlConfig,
) -> Result<String, String> {
    let cfg_str = config_path.display().to_string();
    let state_str = state_dir.display().to_string();
    validate_arg(&cfg_str, "worker config path")?;
    validate_arg(&state_str, "supervisor state_dir")?;

    let q_cfg = shell_quote(&cfg_str);
    let q_state = shell_quote(&state_str);
    let mut script = format!(
        "#!/bin/sh\n\
         # Managed by `rvisor worker join --supervise background`\n\
         set -eu\n\
         STATE_DIR={q_state}\n\
         CONFIG_PATH={q_cfg}\n\
         mkdir -p \"$STATE_DIR\"\n\
         \n\
         supervise_loop() {{\n\
           name=\"$1\"\n\
           bin=\"$2\"\n\
           shift 2\n\
           log=\"$STATE_DIR/$name.log\"\n\
           pidfile=\"$STATE_DIR/$name.pid\"\n\
           (\n\
             while true; do\n\
               \"$bin\" \"$@\" >>\"$log\" 2>&1 || true\n\
               sleep 2\n\
             done\n\
           ) </dev/null >/dev/null 2>&1 &\n\
           echo \"$!\" >\"$pidfile\"\n\
         }}\n\
         \n\
         supervise_loop rvisor-worker /usr/local/bin/rvisor-worker --config \"$CONFIG_PATH\"\n"
    );

    if cfg.relays.enable_data_relay {
        let data_args = data_relay_cli_args(cfg, &state_dir.join("data.sock"))?;
        let quoted = data_args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        script.push_str(&format!(
            "supervise_loop rvisor-worker-data /usr/local/bin/rvisor-worker-data {quoted}\n"
        ));
    }

    if cfg.relays.enable_pager {
        let pager_args = pager_cli_args(
            cfg,
            &state_dir.join("pager.sock"),
            &state_dir.join("pager-cache"),
        )?;
        let quoted = pager_args
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        script.push_str(&format!(
            "supervise_loop rvisor-worker-pager /usr/local/bin/rvisor-worker-pager {quoted}\n"
        ));
    }

    Ok(script)
}

/// Write systemd unit files (in `Systemd` mode) or `rvisor-worker-supervise.sh` (in `Background`
/// mode) into `out_dir`, returning all written paths.
pub fn materialize_supervision_artifacts(
    cfg: &WorkerTomlConfig,
    config_path: &Path,
    effective_supervise: SuperviseMode,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut written = Vec::new();
    match effective_supervise {
        SuperviseMode::Systemd => {
            let worker_unit = out_dir.join("rvisor-worker.service");
            let rendered = render_worker_systemd_unit(config_path, "/usr/local/bin/rvisor-worker")?;
            write_file_atomic(&worker_unit, &rendered)?;
            written.push(worker_unit);

            if cfg.relays.enable_data_relay {
                let p = out_dir.join("rvisor-worker-data.service");
                let unit =
                    render_data_relay_systemd_unit(cfg, "/usr/local/bin/rvisor-worker-data")?;
                write_file_atomic(&p, &unit)?;
                written.push(p);
            }
            if cfg.relays.enable_pager {
                let p = out_dir.join("rvisor-worker-pager.service");
                let unit = render_pager_systemd_unit(cfg, "/usr/local/bin/rvisor-worker-pager")?;
                write_file_atomic(&p, &unit)?;
                written.push(p);
            }
        }
        SuperviseMode::Background | SuperviseMode::Auto => {
            let state_dir = config_path
                .parent()
                .unwrap_or_else(|| Path::new("/var/lib/rvisor"))
                .join("run");
            let script = render_background_supervisor_script(config_path, &state_dir, cfg)?;
            let script_path = out_dir.join("rvisor-worker-supervise.sh");
            write_file_atomic(&script_path, &script)?;
            #[cfg(unix)]
            {
                use std::fs;
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).map_err(
                    |e| {
                        format!(
                            "failed to set executable permissions on `{}`: {e}",
                            script_path.display()
                        )
                    },
                )?;
            }
            written.push(script_path);
        }
    }
    Ok(written)
}

/// Reload systemd and enable/start the worker and enabled companion relay units.
///
/// Uses `RVISOR_SYSTEMCTL_BIN` when set (defaults to `"systemctl"`).
pub fn start_systemd_units(cfg: &WorkerTomlConfig) -> Result<(), String> {
    let systemctl = std::env::var(ENV_SYSTEMCTL_BIN)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "systemctl".to_owned());

    run_systemctl(&systemctl, &["daemon-reload"])?;

    let mut enable_args = vec!["enable", "--now", "rvisor-worker.service"];
    if cfg.relays.enable_data_relay {
        enable_args.push("rvisor-worker-data.service");
    }
    if cfg.relays.enable_pager {
        enable_args.push("rvisor-worker-pager.service");
    }
    run_systemctl(&systemctl, &enable_args)
}

/// Execute the generated background supervisor script (`sh <script_path>`).
pub fn start_background_supervisor(script_path: &Path) -> Result<(), String> {
    let output = Command::new("sh").arg(script_path).output().map_err(|e| {
        format!(
            "failed to launch background supervisor `{}`: {e}",
            script_path.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "background supervisor `{}` failed ({}): {}",
            script_path.display(),
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

fn run_systemctl(bin: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn `{bin}`: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`{bin} {}` failed ({}): {}",
            args.join(" "),
            output.status,
            stderr.trim()
        ));
    }
    Ok(())
}

fn has_complete_svid_paths(cfg: &WorkerTomlConfig) -> bool {
    !cfg.svid.cert_path.trim().is_empty()
        && !cfg.svid.key_path.trim().is_empty()
        && !cfg.svid.trust_bundle_path.trim().is_empty()
        && !cfg.region.trim().is_empty()
}

fn append_tls_args(args: &mut Vec<String>, cfg: &WorkerTomlConfig) -> Result<(), String> {
    let cert = cfg.svid.cert_path.trim();
    let key = cfg.svid.key_path.trim();
    let bundle = cfg.svid.trust_bundle_path.trim();
    let trust_domain = cfg.effective_trust_domain().trim();
    let region = cfg.region.trim();

    validate_arg(cert, "svid.cert_path")?;
    validate_arg(key, "svid.key_path")?;
    validate_arg(bundle, "svid.trust_bundle_path")?;
    validate_arg(trust_domain, "svid.trust_domain")?;
    validate_arg(region, "region")?;

    args.push("--tls-cert".to_owned());
    args.push(cert.to_owned());
    args.push("--tls-key".to_owned());
    args.push(key.to_owned());
    args.push("--tls-trust-bundle".to_owned());
    args.push(bundle.to_owned());
    args.push("--tls-trust-domain".to_owned());
    args.push(trust_domain.to_owned());
    args.push("--tls-region".to_owned());
    args.push(region.to_owned());
    Ok(())
}

fn validate_arg(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if val.bytes().any(|b| b.is_ascii_control()) {
        return Err(format!(
            "{label} must not contain ASCII control characters or newlines"
        ));
    }
    Ok(())
}

fn systemd_quote_arg(arg: &str) -> String {
    let escaped_spec = arg.replace('%', "%%");
    let needs_quotes = escaped_spec
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
    if !needs_quotes {
        return escaped_spec;
    }
    let mut out = String::with_capacity(escaped_spec.len() + 2);
    out.push('"');
    for ch in escaped_spec.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_systemd_exec_start(bin_path: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(systemd_quote_arg(bin_path));
    for a in args {
        parts.push(systemd_quote_arg(a));
    }
    parts.join(" ")
}

#[cfg(test)]
#[path = "supervise_test.rs"]
mod tests;
