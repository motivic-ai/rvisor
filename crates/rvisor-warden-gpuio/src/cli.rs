//! CLI parser and library entry point (`run_broker`) for the standalone broker binary
//! and `rvisor-worker --personality gpuio`.

#[cfg(target_os = "linux")]
use std::io::{self, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::fd::{OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::Duration;

use rvisor_common::cli::{
    format_version,
    lexopt::{Arg, Parser},
};
use rvisor_protocol::{BINARY_VERSION_TAG, JobId};

#[cfg(not(target_os = "linux"))]
use crate::error::BrokerError;
use crate::error::Result;
use crate::protocol::{
    DEFAULT_ARENA_BASE, DEFAULT_ARENA_SIZE, DEFAULT_MAX_IOCTL_PARAM_LEN, DEFAULT_WORKER_COUNT,
};
#[cfg(target_os = "linux")]
use crate::server::BrokerServer;
#[cfg(target_os = "linux")]
use crate::sys;

const DEFAULT_COMMIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_REPLY_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Configuration for the GPU device broker server.
#[derive(Clone, Debug)]
pub struct BrokerConfig {
    /// Listening Unix domain socket path.
    pub socket_path: PathBuf,
    /// Owning sandbox/job identifier reported by `GetState` (defaults to [`JobId::ZERO`]).
    pub job_id: JobId,
    /// Fixed virtual address at which both broker and wardens map the shared arena.
    pub arena_base: u64,
    /// Size of the shared parameter arena in bytes (page-aligned, `>= 64 KiB`).
    pub arena_size: usize,
    /// Number of threads in the bounded blocking-ioctl worker pool.
    pub workers: usize,
    /// Maximum time a standby waits for running ioctls of the fenced epoch.
    pub commit_drain_timeout: Duration,
    /// How long the broker keeps retrying to write one reply into a warden's full socket,
    /// counted from the start of that reply's write. A retry is made only after a clock reading
    /// that found time left, and may finish later; a reply still incomplete when a reading finds
    /// none ends that connection.
    pub reply_send_timeout: Duration,
    /// Maximum allowed ioctl parameter block length in bytes (default 1 MiB).
    pub max_ioctl_param_len: u32,
    /// Allowed absolute directory prefixes for `OpenDevice` (default `["/dev"]`).
    pub allowed_prefixes: Vec<PathBuf>,
    /// Require every opened device descriptor to be a Linux character device (`S_ISCHR`),
    /// even outside `/dev`. NVIDIA nodes under `/dev` always enforce `S_ISCHR` and exact
    /// `(major, minor)` matching regardless of this flag.
    pub require_char_devices: bool,
}

impl BrokerConfig {
    /// Creates a [`BrokerConfig`] with sensible production defaults for `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            job_id: JobId::ZERO,
            arena_base: DEFAULT_ARENA_BASE,
            arena_size: DEFAULT_ARENA_SIZE,
            workers: DEFAULT_WORKER_COUNT,
            commit_drain_timeout: DEFAULT_COMMIT_DRAIN_TIMEOUT,
            reply_send_timeout: DEFAULT_REPLY_SEND_TIMEOUT,
            max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
            allowed_prefixes: vec![PathBuf::from("/dev")],
            require_char_devices: false,
        }
    }
}

/// Parsed command-line options for running the GPU device broker.
#[derive(Clone, Debug)]
pub struct CliOptions {
    pub config: BrokerConfig,
    pub ready_fd: Option<RawFd>,
}

/// Usage message for `rvisor-warden-gpuio`.
pub const USAGE: &str = "\
Usage: rvisor-warden-gpuio --socket <path> [options]

Options:
  --socket <path>            Unix domain socket path to bind and listen on (required)
  --job-id <job_id>          Owning JobId (job-..., default: the zero id)
  --arena-size <bytes>       Shared parameter arena size in bytes (default: 16777216)
  --arena-base <addr>        Fixed virtual address for arena, hex 0x... or dec (default: 0x300000000000)
  --workers <n>              Bounded blocking-ioctl worker threads (default: 8)
  --max-ioctl-param <bytes>  Maximum ioctl parameter block length (default: 1048576)
  --allow-prefix <prefix>    Allowed device path prefix; repeatable (default: /dev)
  --require-char-devices     Refuse OpenDevice targets that are not character devices
  --ready-fd <fd>            Write readiness line to inherited FD and close it (default: stdout)
  -V, --version              Show version and exit
  -h, --help                 Show this help message and exit";

#[derive(Clone, Debug)]
enum CliAction {
    Run(CliOptions),
    Help,
    Version,
}

fn next_string_value(parser: &mut Parser, flag: &str) -> std::result::Result<String, String> {
    let val = parser
        .value()
        .map_err(|_| format!("missing value for {flag}"))?;
    val.into_string()
        .map_err(|v| format!("non-UTF-8 value for {flag}: `{}`", v.to_string_lossy()))
}

fn parse_cli_action<I, S>(args: I) -> std::result::Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut parser = Parser::from_args(args.into_iter().map(|s| s.as_ref().to_owned()));
    let mut socket_path: Option<PathBuf> = None;
    let mut job_id: JobId = JobId::ZERO;
    let mut arena_size: usize = DEFAULT_ARENA_SIZE;
    let mut arena_base: u64 = DEFAULT_ARENA_BASE;
    let mut workers: usize = DEFAULT_WORKER_COUNT;
    let mut max_ioctl_param_len: u32 = DEFAULT_MAX_IOCTL_PARAM_LEN;
    let mut allowed_prefixes: Vec<PathBuf> = Vec::new();
    let mut require_char_devices = false;
    let mut ready_fd: Option<RawFd> = None;

    while let Some(arg) = parser.next().map_err(|e| format!("{e}\n\n{USAGE}"))? {
        match arg {
            Arg::Short('h') => {
                if parser.optional_value().is_some() {
                    return Err(format!("-h does not take a value\n\n{USAGE}"));
                }
                return Ok(CliAction::Help);
            }
            Arg::Long("help") => {
                if parser.optional_value().is_some() {
                    return Err(format!("--help does not take a value\n\n{USAGE}"));
                }
                return Ok(CliAction::Help);
            }
            Arg::Short('V') => {
                if parser.optional_value().is_some() {
                    return Err(format!("-V does not take a value\n\n{USAGE}"));
                }
                return Ok(CliAction::Version);
            }
            Arg::Long("version") => {
                if parser.optional_value().is_some() {
                    return Err(format!("--version does not take a value\n\n{USAGE}"));
                }
                return Ok(CliAction::Version);
            }
            Arg::Long("socket") => {
                let val = next_string_value(&mut parser, "--socket")?;
                socket_path = Some(PathBuf::from(val));
            }
            Arg::Long("job-id") => {
                let val = next_string_value(&mut parser, "--job-id")?;
                job_id = val
                    .parse::<JobId>()
                    .map_err(|e| format!("invalid --job-id `{val}`: {e}"))?;
            }
            Arg::Long("arena-size") => {
                let val = next_string_value(&mut parser, "--arena-size")?;
                arena_size = parse_u64_flexible(&val)
                    .and_then(|v| usize::try_from(v).map_err(|_| "overflow".to_owned()))
                    .map_err(|e| format!("invalid --arena-size `{val}`: {e}"))?;
            }
            Arg::Long("arena-base") => {
                let val = next_string_value(&mut parser, "--arena-base")?;
                arena_base = parse_u64_flexible(&val)
                    .map_err(|e| format!("invalid --arena-base `{val}`: {e}"))?;
            }
            Arg::Long("workers") => {
                let val = next_string_value(&mut parser, "--workers")?;
                workers = val
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --workers `{val}`: {e}"))?;
            }
            Arg::Long("max-ioctl-param") => {
                let val = next_string_value(&mut parser, "--max-ioctl-param")?;
                max_ioctl_param_len = parse_u64_flexible(&val)
                    .and_then(|v| u32::try_from(v).map_err(|_| "overflow".to_owned()))
                    .map_err(|e| format!("invalid --max-ioctl-param `{val}`: {e}"))?;
            }
            Arg::Long("allow-prefix") => {
                let val = next_string_value(&mut parser, "--allow-prefix")?;
                allowed_prefixes.push(PathBuf::from(val));
            }
            Arg::Long("require-char-devices") => {
                if parser.optional_value().is_some() {
                    return Err(format!(
                        "--require-char-devices does not take a value\n\n{USAGE}"
                    ));
                }
                require_char_devices = true;
            }
            Arg::Long("ready-fd") => {
                let val = next_string_value(&mut parser, "--ready-fd")?;
                let fd = val
                    .parse::<RawFd>()
                    .map_err(|e| format!("invalid --ready-fd `{val}`: {e}"))?;
                if fd < 0 {
                    return Err(format!("--ready-fd must be non-negative, got {fd}"));
                }
                ready_fd = Some(fd);
            }
            Arg::Short(c) => {
                return Err(format!("unknown argument `-{c}`\n\n{USAGE}"));
            }
            Arg::Long(flag) => {
                return Err(format!("unknown argument `--{flag}`\n\n{USAGE}"));
            }
            Arg::Value(v) => {
                return Err(format!(
                    "unknown argument `{}`\n\n{USAGE}",
                    v.to_string_lossy()
                ));
            }
        }
    }

    let Some(socket_path) = socket_path else {
        return Err(format!("missing required --socket <path>\n\n{USAGE}"));
    };

    if allowed_prefixes.is_empty() {
        allowed_prefixes.push(PathBuf::from("/dev"));
    }

    Ok(CliAction::Run(CliOptions {
        config: BrokerConfig {
            socket_path,
            job_id,
            arena_base,
            arena_size,
            workers,
            commit_drain_timeout: DEFAULT_COMMIT_DRAIN_TIMEOUT,
            reply_send_timeout: DEFAULT_REPLY_SEND_TIMEOUT,
            max_ioctl_param_len,
            allowed_prefixes,
            require_char_devices,
        },
        ready_fd,
    }))
}

/// Parses CLI arguments (excluding `argv[0]`).
///
/// Returns `Ok(None)` if `--help` / `-h` or `--version` / `-V` was requested.
pub fn parse_cli_args<I, S>(args: I) -> std::result::Result<Option<CliOptions>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    match parse_cli_action(args)? {
        CliAction::Run(opts) => Ok(Some(opts)),
        CliAction::Help | CliAction::Version => Ok(None),
    }
}

fn parse_u64_flexible(s: &str) -> std::result::Result<u64, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| e.to_string())
    } else {
        s.parse::<u64>().map_err(|e| e.to_string())
    }
}

/// Binds the broker, emits readiness on `ready_fd` (or `stdout`), and runs until
/// last-detach teardown.
///
/// Takes an [`OwnedFd`] when `ready_fd` is provided so readiness signaling and closing
/// require zero `unsafe` code for library callers (such as `rvisor-worker --personality gpuio`).
///
/// On non-Linux hosts, returns [`crate::BrokerError::Os`] with `ENOSYS`.
#[cfg(target_os = "linux")]
pub fn run_broker(config: BrokerConfig, ready_fd: Option<OwnedFd>) -> Result<()> {
    let server = BrokerServer::bind(config)?;
    let ready_line = format!(
        "READY socket={} arena_base={:#x} arena_size={}\n",
        server.socket_path().display(),
        server.arena_base(),
        server.arena_size()
    );

    if let Some(fd) = ready_fd {
        sys::write_all_raw(fd.as_raw_fd(), ready_line.as_bytes())?;
        // Dropping `fd` cleanly closes the readiness pipe so parent readers observe EOF.
        drop(fd);
    } else {
        let mut stdout = io::stdout().lock();
        stdout.write_all(ready_line.as_bytes())?;
        stdout.flush()?;
    }

    server.run()
}

/// Non-Linux stub for [`run_broker`]; always returns `ENOSYS`.
#[cfg(not(target_os = "linux"))]
pub fn run_broker(_config: BrokerConfig, _ready_fd: Option<OwnedFd>) -> Result<()> {
    Err(BrokerError::Os {
        errno: libc::ENOSYS,
        detail: "rvisor-warden-gpuio device broker is only supported on Linux".to_owned(),
    })
}

/// Full CLI driver returning a POSIX exit status (`0` on clean exit, `2` on usage error,
/// `1` on runtime failure or unsupported OS).
pub fn run_broker_cli<I, S>(args: I) -> i32
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let opts = match parse_cli_action(args) {
        Ok(CliAction::Run(opts)) => opts,
        Ok(CliAction::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Ok(CliAction::Version) => {
            println!(
                "{}",
                format_version("rvisor-warden-gpuio", BINARY_VERSION_TAG)
            );
            return 0;
        }
        Err(msg) => {
            eprintln!("rvisor-warden-gpuio: {msg}");
            return 2;
        }
    };

    #[cfg(target_os = "linux")]
    let ready_owned = match opts.ready_fd {
        None => None,
        Some(fd) if fd <= 2 => match sys::dup_cloexec(fd) {
            Ok(dup) => Some(dup),
            Err(err) => {
                eprintln!("rvisor-warden-gpuio: invalid --ready-fd {fd}: {err}");
                return 2;
            }
        },
        Some(fd) => {
            // Verify the inherited FD is actually open before taking ownership in the CLI entrypoint.
            if let Err(err) = sys::fstat_identity(fd) {
                eprintln!("rvisor-warden-gpuio: invalid --ready-fd {fd}: {err}");
                return 2;
            }
            // SAFETY: In the CLI process entrypoint, `--ready-fd <fd>` (> 2) transfers sole
            // ownership of an inherited readiness pipe FD from the parent process.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    };

    #[cfg(not(target_os = "linux"))]
    let ready_owned: Option<OwnedFd> = None;

    match run_broker(opts.config, ready_owned) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("rvisor-warden-gpuio: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_args_defaults_and_overrides() {
        let opts = parse_cli_args(["--socket", "/tmp/example.sock"])
            .unwrap()
            .unwrap();
        assert_eq!(opts.config.socket_path, PathBuf::from("/tmp/example.sock"));
        assert_eq!(opts.config.arena_size, DEFAULT_ARENA_SIZE);
        assert_eq!(opts.config.arena_base, DEFAULT_ARENA_BASE);
        assert_eq!(opts.config.workers, DEFAULT_WORKER_COUNT);
        assert_eq!(opts.config.max_ioctl_param_len, DEFAULT_MAX_IOCTL_PARAM_LEN);
        assert_eq!(opts.config.allowed_prefixes, vec![PathBuf::from("/dev")]);
        assert!(!opts.config.require_char_devices);
        assert_eq!(opts.ready_fd, None);

        let custom = parse_cli_args([
            "--socket",
            "/run/gpuio.sock",
            "--arena-size",
            "2097152",
            "--arena-base",
            "0x320000000000",
            "--workers",
            "4",
            "--max-ioctl-param",
            "65536",
            "--allow-prefix",
            "/dev",
            "--allow-prefix",
            "/var/tmp/test",
            "--require-char-devices",
            "--ready-fd",
            "5",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(custom.config.arena_size, 2 * 1024 * 1024);
        assert_eq!(custom.config.arena_base, 0x3200_0000_0000);
        assert_eq!(custom.config.workers, 4);
        assert_eq!(custom.config.max_ioctl_param_len, 65_536);
        assert_eq!(
            custom.config.allowed_prefixes,
            vec![PathBuf::from("/dev"), PathBuf::from("/var/tmp/test")]
        );
        assert!(custom.config.require_char_devices);
        assert_eq!(custom.ready_fd, Some(5));

        assert!(parse_cli_args(["--help"]).unwrap().is_none());
        assert!(parse_cli_args(["-h"]).unwrap().is_none());
        assert!(parse_cli_args(["--version"]).unwrap().is_none());
        assert!(parse_cli_args(["-V"]).unwrap().is_none());
        assert!(parse_cli_args(Vec::<&str>::new()).is_err());
    }

    #[test]
    fn parse_cli_args_supports_equals_syntax_version_and_rejects_bool_values() {
        assert!(matches!(parse_cli_action(["-V"]), Ok(CliAction::Version)));
        assert!(matches!(
            parse_cli_action(["--version"]),
            Ok(CliAction::Version)
        ));
        assert!(USAGE.contains("-V, --version"));

        let custom = parse_cli_args([
            "--socket=/run/gpuio.sock",
            &format!("--job-id={}", JobId::ZERO),
            "--arena-size=2097152",
            "--arena-base=0x320000000000",
            "--workers=4",
            "--max-ioctl-param=65536",
            "--allow-prefix=/dev",
            "--allow-prefix=/var/tmp/test",
            "--require-char-devices",
            "--ready-fd=5",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(custom.config.socket_path, PathBuf::from("/run/gpuio.sock"));
        assert_eq!(custom.config.job_id, JobId::ZERO);
        assert_eq!(custom.config.arena_size, 2 * 1024 * 1024);
        assert_eq!(custom.config.arena_base, 0x3200_0000_0000);
        assert_eq!(custom.config.workers, 4);
        assert_eq!(custom.config.max_ioctl_param_len, 65_536);
        assert_eq!(
            custom.config.allowed_prefixes,
            vec![PathBuf::from("/dev"), PathBuf::from("/var/tmp/test")]
        );
        assert!(custom.config.require_char_devices);
        assert_eq!(custom.ready_fd, Some(5));

        for bad in [
            vec!["--socket=/run/gpuio.sock", "--require-char-devices=true"],
            vec!["--socket=/run/gpuio.sock", "--require-char-devices=false"],
            vec!["--help=1"],
            vec!["--version=1"],
            vec!["-h=1"],
            vec!["-V=1"],
        ] {
            assert!(
                parse_cli_args(&bad).is_err(),
                "expected usage error for {bad:?}"
            );
        }

        assert_eq!(run_broker_cli(["-V"]), 0);
        assert_eq!(run_broker_cli(["--version"]), 0);
        assert_eq!(
            run_broker_cli(["--socket=/tmp/x", "--require-char-devices=true"]),
            2
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_stubs_fail_with_enosys_and_exit_code() {
        let err = run_broker(BrokerConfig::new("/tmp/non_linux.sock"), None)
            .expect_err("run_broker must fail on non-Linux");
        assert_eq!(err.raw_os_error(), Some(libc::ENOSYS));
        assert_eq!(run_broker_cli(["--help"]), 0);
        assert_eq!(run_broker_cli(Vec::<&str>::new()), 2);
        assert_eq!(run_broker_cli(["--socket", "/tmp/non_linux.sock"]), 1);
    }
}
