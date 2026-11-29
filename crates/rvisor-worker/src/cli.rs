#![forbid(unsafe_code)]

//! Single-bundle CLI parsing and personality dispatch for `rvisor-worker`.

use std::env;
use std::path::{Path, PathBuf};

/// Execution personalities bundled inside the single static `rvisor-worker` binary.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Personality {
    Worker,
    Pager,
    Switch,
    Gpuio,
}

impl Personality {
    /// Parse a `--personality` flag value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "worker" => Some(Self::Worker),
            "pager" => Some(Self::Pager),
            "switch" => Some(Self::Switch),
            "gpuio" => Some(Self::Gpuio),
            _ => None,
        }
    }

    /// Infer the default personality from `argv[0]`'s file basename.
    pub fn from_argv0(arg0: &str) -> Self {
        let basename = Path::new(arg0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(arg0);
        match basename {
            "rvisor-worker-pager" | "pager" => Self::Pager,
            "rvisor-worker-switch" | "switch" => Self::Switch,
            "rvisor-warden-gpuio" | "gpuio" => Self::Gpuio,
            _ => Self::Worker,
        }
    }

    /// Canonical personality name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Pager => "pager",
            Self::Switch => "switch",
            Self::Gpuio => "gpuio",
        }
    }

    /// Usage string printed on `--help`.
    pub const fn usage(self) -> &'static str {
        match self {
            Self::Worker => {
                "Usage: rvisor-worker [--personality <worker|pager|switch|gpuio>] [OPTIONS]\n\n\
                 Per-machine worker bundle supervisor.\n\n\
                 Required options (worker personality):\n\
                   --control-plane <host:port>   Control-plane endpoint to join\n\
                   --listen <host:port>          Local TCP address to bind (supports 127.0.0.1:0)\n\
                   --blob-dir <dir>              Local content-addressed blob directory\n\
                   --journal-dir <dir>           Restart-surviving worker journal directory\n\n\
                 Optional options:\n\
                   --warden-bin <path>           Path to rvisor-warden binary (default: sibling rvisor-warden)\n\
                   --identity <name>             Worker identity reported on join (default: local hostname)\n\
                   --reclaimable                 Mark host as reclaimable (spot) capacity\n\
                   --reclaim-notice-ms <ms>      Reclaim warning budget in milliseconds (default: 0)\n\
                   --addr-file <path>            Write bound --listen address atomically to file\n\
                   -h, --help                    Print this help message and exit\n"
            }
            Self::Pager => {
                "Usage: rvisor-worker-pager [OPTIONS]\n\
                   or: rvisor-worker --personality pager [OPTIONS]\n\n\
                 Per-machine blob cache daemon and shared-volume call relay.\n\
                 Run with --help for full pager daemon options.\n"
            }
            Self::Switch => {
                "Usage: rvisor-worker-switch [OPTIONS]\n\
                   or: rvisor-worker --personality switch [OPTIONS]\n\n\
                 Per-machine virtual switch, tunneling, egress rules, and name resolution.\n\
                 Run with --help for full switch daemon options.\n"
            }
            Self::Gpuio => {
                "Usage: rvisor-warden-gpuio [OPTIONS]\n\
                   or: rvisor-worker --personality gpuio [OPTIONS]\n\n\
                 Per-sandbox GPU device broker holding device descriptors across warden upgrades.\n\
                 Run with --help for full gpuio broker options.\n"
            }
        }
    }
}

/// Validated runtime configuration for the `worker` personality.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerConfig {
    pub control_plane: String,
    pub listen: String,
    pub blob_dir: PathBuf,
    pub journal_dir: PathBuf,
    pub warden_bin: Option<PathBuf>,
    pub identity: Option<String>,
    pub reclaimable: bool,
    pub reclaim_notice_ms: u32,
    pub addr_file: Option<PathBuf>,
}

impl WorkerConfig {
    /// Resolve the `rvisor-warden` executable path, defaulting to a sibling binary
    /// next to the current executable.
    pub fn resolved_warden_bin(&self) -> PathBuf {
        if let Some(ref path) = self.warden_bin {
            return path.clone();
        }
        if let Ok(exe) = env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join("rvisor-warden");
            if sibling.is_file() {
                return sibling;
            }
            // During `cargo test`, test binaries live under `target/<profile>/deps`.
            if let Some(parent) = dir.parent() {
                let parent_sibling = parent.join("rvisor-warden");
                if parent_sibling.is_file() {
                    return parent_sibling;
                }
            }
            return sibling;
        }
        PathBuf::from("rvisor-warden")
    }
}

/// Top-level action decided from command-line arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliAction {
    Help(Personality),
    RunPersonality {
        personality: Personality,
        args: Vec<String>,
    },
    RunWorker(WorkerConfig),
}

/// Parse `argv[0]` and argument vector into a [`CliAction`].
pub fn parse_args<I, S>(argv0: &str, args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut personality = Personality::from_argv0(argv0);
    let mut rest = Vec::with_capacity(raw.len());

    let mut i = 0;
    let mut after_double_dash = false;
    while i < raw.len() {
        let arg = &raw[i];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            rest.push(arg.clone());
        } else if !after_double_dash && arg == "--personality" {
            i += 1;
            let Some(val) = raw.get(i) else {
                return Err("--personality requires a value (worker|pager|switch|gpuio)".into());
            };
            personality = Personality::parse(val).ok_or_else(|| {
                format!("unknown --personality `{val}` (expected worker, pager, switch, or gpuio)")
            })?;
        } else if !after_double_dash && let Some(val) = arg.strip_prefix("--personality=") {
            personality = Personality::parse(val).ok_or_else(|| {
                format!("unknown --personality `{val}` (expected worker, pager, switch, or gpuio)")
            })?;
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }

    if personality != Personality::Worker {
        return Ok(CliAction::RunPersonality {
            personality,
            args: rest,
        });
    }

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(CliAction::Help(personality));
    }

    parse_worker_args(&rest).map(CliAction::RunWorker)
}

fn parse_worker_args(args: &[String]) -> Result<WorkerConfig, String> {
    let mut control_plane: Option<String> = None;
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut journal_dir: Option<PathBuf> = None;
    let mut warden_bin: Option<PathBuf> = None;
    let mut identity: Option<String> = None;
    let mut reclaimable = false;
    let mut reclaim_notice_ms: u32 = 0;
    let mut addr_file: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };

        let mut next_val = |name: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };

        match flag {
            "--control-plane" => control_plane = Some(next_val("--control-plane")?),
            "--listen" => listen = Some(next_val("--listen")?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_val("--blob-dir")?)),
            "--journal-dir" => journal_dir = Some(PathBuf::from(next_val("--journal-dir")?)),
            "--warden-bin" => warden_bin = Some(PathBuf::from(next_val("--warden-bin")?)),
            "--identity" => identity = Some(next_val("--identity")?),
            "--reclaimable" => {
                if inline_val.is_some() {
                    return Err("--reclaimable does not take a value".into());
                }
                reclaimable = true;
            }
            "--reclaim-notice-ms" => {
                let raw = next_val("--reclaim-notice-ms")?;
                reclaim_notice_ms = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --reclaim-notice-ms value `{raw}`: {e}"))?;
            }
            "--addr-file" => addr_file = Some(PathBuf::from(next_val("--addr-file")?)),
            other => return Err(format!("unknown option `{other}` (run with --help)")),
        }
        i += 1;
    }

    let control_plane = control_plane
        .ok_or_else(|| "missing required option --control-plane <host:port>".to_owned())?;
    let listen = listen.ok_or_else(|| "missing required option --listen <host:port>".to_owned())?;
    let blob_dir = blob_dir.ok_or_else(|| "missing required option --blob-dir <dir>".to_owned())?;
    let journal_dir =
        journal_dir.ok_or_else(|| "missing required option --journal-dir <dir>".to_owned())?;

    Ok(WorkerConfig {
        control_plane,
        listen,
        blob_dir,
        journal_dir,
        warden_bin,
        identity,
        reclaimable,
        reclaim_notice_ms,
        addr_file,
    })
}

/// Process entrypoint invoked by `src/main.rs`. Returns the exit status code.
pub fn main_entry() -> i32 {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_else(|| "rvisor-worker".to_owned());
    match parse_args(&argv0, args) {
        Ok(CliAction::Help(personality)) => {
            print!("{}", personality.usage());
            0
        }
        Ok(CliAction::RunPersonality { personality, args }) => match personality {
            Personality::Pager => match rvisor_worker_pager::run_pager_main(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-pager: {err}");
                    1
                }
            },
            Personality::Switch => match rvisor_worker_switch::run_cli(&args) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("rvisor-worker-switch: {err}");
                    1
                }
            },
            Personality::Gpuio => rvisor_warden_gpuio::run_broker_cli(&args),
            Personality::Worker => unreachable!("RunPersonality is only produced for non-worker"),
        },
        Ok(CliAction::RunWorker(config)) => match crate::worker::run(config) {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("rvisor-worker: error: {err}");
                1
            }
        },
        Err(err) => {
            eprintln!("rvisor-worker: {err}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv0_dispatch_matches_bundle_personalities() {
        assert_eq!(
            Personality::from_argv0("rvisor-worker"),
            Personality::Worker
        );
        assert_eq!(
            Personality::from_argv0("/usr/local/bin/rvisor-worker-pager"),
            Personality::Pager
        );
        assert_eq!(
            Personality::from_argv0("/opt/bin/rvisor-worker-switch"),
            Personality::Switch
        );
        assert_eq!(
            Personality::from_argv0("rvisor-warden-gpuio"),
            Personality::Gpuio
        );
    }

    #[test]
    fn explicit_personality_overrides_argv0() {
        let act = parse_args(
            "/usr/bin/rvisor-worker-pager",
            ["--personality", "switch", "--help"],
        )
        .unwrap();
        assert_eq!(
            act,
            CliAction::RunPersonality {
                personality: Personality::Switch,
                args: vec!["--help".into()],
            }
        );

        let gpu = parse_args(
            "rvisor-worker",
            ["--personality=gpuio", "--socket", "/tmp/g.sock"],
        )
        .unwrap();
        assert_eq!(
            gpu,
            CliAction::RunPersonality {
                personality: Personality::Gpuio,
                args: vec!["--socket".into(), "/tmp/g.sock".into()],
            }
        );

        let worker_help = parse_args("rvisor-worker", ["--help"]).unwrap();
        assert_eq!(worker_help, CliAction::Help(Personality::Worker));
    }

    #[test]
    fn parse_worker_full_cli_flags() {
        let act = parse_args(
            "rvisor-worker",
            [
                "--control-plane",
                "127.0.0.1:7000",
                "--listen=127.0.0.1:0",
                "--blob-dir",
                "/tmp/b",
                "--journal-dir",
                "/tmp/j",
                "--warden-bin",
                "/tmp/warden",
                "--identity",
                "spot-1",
                "--reclaimable",
                "--reclaim-notice-ms",
                "120000",
                "--addr-file",
                "/tmp/w.addr",
            ],
        )
        .unwrap();
        assert_eq!(
            act,
            CliAction::RunWorker(WorkerConfig {
                control_plane: "127.0.0.1:7000".into(),
                listen: "127.0.0.1:0".into(),
                blob_dir: PathBuf::from("/tmp/b"),
                journal_dir: PathBuf::from("/tmp/j"),
                warden_bin: Some(PathBuf::from("/tmp/warden")),
                identity: Some("spot-1".into()),
                reclaimable: true,
                reclaim_notice_ms: 120_000,
                addr_file: Some(PathBuf::from("/tmp/w.addr")),
            })
        );
    }
}
