//! Supervision modes (`systemd` units and detached background supervisor scripts).

use std::path::Path;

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

/// Render the primary `rvisor-worker.service` systemd unit file.
pub fn render_worker_systemd_unit(config_path: &Path, worker_bin: &str) -> String {
    let cfg = config_path.display();
    format!(
        "[Unit]\n\
         Description=rvisor sandbox worker daemon\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={worker_bin} --config {cfg}\n\
         Restart=always\n\
         RestartSec=2\n\
         LimitNOFILE=1048576\n\
         LimitNPROC=infinity\n\
         OOMScoreAdjust=-500\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// Render a companion relay systemd unit (`rvisor-worker-data` or `rvisor-worker-pager`).
pub fn render_relay_systemd_unit(service_name: &str, bin_path: &str, config_path: &Path) -> String {
    let cfg = config_path.display();
    format!(
        "[Unit]\n\
         Description=rvisor companion relay ({service_name})\n\
         After=network-online.target rvisor-worker.service\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={bin_path} --config {cfg}\n\
         Restart=always\n\
         RestartSec=2\n\
         LimitNOFILE=1048576\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// Render a detached POSIX shell supervisor script (`rvisor-worker-supervise.sh`) for
/// container/VM environments without `systemd` (e.g. Vast.ai, Docker, WSL2).
pub fn render_background_supervisor_script(
    config_path: &Path,
    state_dir: &Path,
    enable_data_relay: bool,
    enable_pager: bool,
) -> String {
    let cfg = crate::fleet::shell_quote(&config_path.display().to_string());
    let state = crate::fleet::shell_quote(&state_dir.display().to_string());
    let mut script = format!(
        "#!/bin/sh\n\
         # Managed by `rvisor worker join --supervise background`\n\
         set -eu\n\
         STATE_DIR={state}\n\
         CONFIG_PATH={cfg}\n\
         mkdir -p \"$STATE_DIR\"\n\
         \n\
         supervise_loop() {{\n\
           name=\"$1\"\n\
           bin=\"$2\"\n\
           log=\"$STATE_DIR/$name.log\"\n\
           pidfile=\"$STATE_DIR/$name.pid\"\n\
           (\n\
             while true; do\n\
               \"$bin\" --config \"$CONFIG_PATH\" >>\"$log\" 2>&1 || true\n\
               sleep 2\n\
             done\n\
           ) </dev/null >/dev/null 2>&1 &\n\
           echo \"$!\" >\"$pidfile\"\n\
         }}\n\
         \n\
         supervise_loop rvisor-worker /usr/local/bin/rvisor-worker\n"
    );
    if enable_data_relay {
        script.push_str("supervise_loop rvisor-worker-data /usr/local/bin/rvisor-worker-data\n");
    }
    if enable_pager {
        script.push_str("supervise_loop rvisor-worker-pager /usr/local/bin/rvisor-worker-pager\n");
    }
    script
}
