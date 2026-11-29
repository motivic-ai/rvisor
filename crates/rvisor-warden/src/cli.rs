//! Command-line argument parsing for `rvisor-warden`.
//!
//! Supports two execution modes:
//! 1. Control-socket supervision mode (worker / Gate G1 contract):
//!    `rvisor-warden --control-socket <path> --blob-dir <dir> --exit-journal <path>`
//! 2. Direct local execution mode (Issue #6 conformance/benchmark contract):
//!    `rvisor-warden --run <elf-path> [-- <guest-args...>]`

use std::ffi::OsString;
use std::path::PathBuf;

use rvisor_protocol::{MIN_SUPPORTED_PROTOCOL_VERSION, PROTOCOL_VERSION, RECORD_VERSION};

/// Arguments for control-socket supervision mode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControlSocketArgs {
    pub control_socket: PathBuf,
    pub blob_dir: PathBuf,
    pub exit_journal: PathBuf,
}

/// Arguments for direct standalone ELF execution (`--run`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectRunArgs {
    pub elf_path: PathBuf,
    /// Optional local blob directory for `--snapshot-roundtrip <dir>`: launches the guest,
    /// waits for a `ready` line on stdout, captures a live full snapshot, tears down the
    /// original, lazily restores from the snapshot, and prints timing metrics.
    pub snapshot_roundtrip_dir: Option<PathBuf>,
    pub guest_args: Vec<OsString>,
}

/// Parsed top-level CLI command for `rvisor-warden`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WardenCommand {
    /// Bind `--control-socket` and supervise a sandbox driven by `WardenControlMessage`.
    ControlSocket(ControlSocketArgs),
    /// Execute a static ELF directly without a control socket or blob directory.
    DirectRun(DirectRunArgs),
    /// Print CLI help text and exit 0.
    Help,
    /// Print binary version and exit 0.
    Version,
    /// Print supported wire protocol and record versions and exit 0.
    WireVersion,
}

/// Parse CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, T>(args: I) -> Result<WardenCommand, String>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into).peekable();

    let mut control_socket: Option<PathBuf> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut exit_journal: Option<PathBuf> = None;
    let mut run_elf: Option<PathBuf> = None;
    let mut snapshot_roundtrip_dir: Option<PathBuf> = None;
    let mut guest_args: Vec<OsString> = Vec::new();
    let mut saw_double_dash = false;

    while let Some(arg) = iter.next() {
        if arg == "--" {
            saw_double_dash = true;
            guest_args.extend(iter);
            break;
        }

        if let Some(s) = arg.to_str() {
            match s {
                "-h" | "--help" => return Ok(WardenCommand::Help),
                "-V" | "--version" => return Ok(WardenCommand::Version),
                "--wire-version" => return Ok(WardenCommand::WireVersion),
                "--control-socket" => {
                    let val = take_path_value("--control-socket", iter.next())?;
                    set_once(&mut control_socket, "--control-socket", val)?;
                    continue;
                }
                "--blob-dir" => {
                    let val = take_path_value("--blob-dir", iter.next())?;
                    set_once(&mut blob_dir, "--blob-dir", val)?;
                    continue;
                }
                "--exit-journal" => {
                    let val = take_path_value("--exit-journal", iter.next())?;
                    set_once(&mut exit_journal, "--exit-journal", val)?;
                    continue;
                }
                "--run" => {
                    let val = take_path_value("--run", iter.next())?;
                    set_once(&mut run_elf, "--run", val)?;
                    continue;
                }
                "--snapshot-roundtrip" => {
                    let val = take_path_value("--snapshot-roundtrip", iter.next())?;
                    set_once(&mut snapshot_roundtrip_dir, "--snapshot-roundtrip", val)?;
                    continue;
                }
                _ => {}
            }
        }

        if let Some(val) = split_flag_equals(&arg, "--control-socket=") {
            set_once(&mut control_socket, "--control-socket", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--blob-dir=") {
            set_once(&mut blob_dir, "--blob-dir", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--exit-journal=") {
            set_once(&mut exit_journal, "--exit-journal", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--run=") {
            set_once(&mut run_elf, "--run", val)?;
        } else if let Some(val) = split_flag_equals(&arg, "--snapshot-roundtrip=") {
            set_once(&mut snapshot_roundtrip_dir, "--snapshot-roundtrip", val)?;
        } else {
            return Err(format!("unexpected argument `{}`", arg.to_string_lossy()));
        }
    }

    let has_control_flags =
        control_socket.is_some() || blob_dir.is_some() || exit_journal.is_some();

    if let Some(elf_path) = run_elf {
        if has_control_flags {
            return Err(
                "`--run` cannot be combined with `--control-socket`, `--blob-dir`, or `--exit-journal`"
                    .into(),
            );
        }
        return Ok(WardenCommand::DirectRun(DirectRunArgs {
            elf_path,
            snapshot_roundtrip_dir,
            guest_args,
        }));
    }

    if snapshot_roundtrip_dir.is_some() {
        return Err("`--snapshot-roundtrip <dir>` is only valid with `--run <elf-path>`".into());
    }

    if saw_double_dash {
        return Err("`-- <guest-args...>` is only valid with `--run <elf-path>`".into());
    }

    if !has_control_flags {
        return Err(
            "missing required mode: pass `--control-socket <path> --blob-dir <dir> --exit-journal <path>` or `--run <elf-path>`"
                .into(),
        );
    }

    let mut missing = Vec::new();
    if control_socket.is_none() {
        missing.push("--control-socket");
    }
    if blob_dir.is_none() {
        missing.push("--blob-dir");
    }
    if exit_journal.is_none() {
        missing.push("--exit-journal");
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing required control-socket argument(s): {}",
            missing.join(", ")
        ));
    }

    Ok(WardenCommand::ControlSocket(ControlSocketArgs {
        control_socket: control_socket.expect("checked"),
        blob_dir: blob_dir.expect("checked"),
        exit_journal: exit_journal.expect("checked"),
    }))
}

fn take_path_value(flag: &str, value: Option<OsString>) -> Result<PathBuf, String> {
    let Some(val) = value else {
        return Err(format!("`{flag}` requires a path value"));
    };
    if val.is_empty() {
        return Err(format!("`{flag}` path must not be empty"));
    }
    Ok(PathBuf::from(val))
}

fn set_once(slot: &mut Option<PathBuf>, flag: &str, value: PathBuf) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate flag `{flag}`"));
    }
    *slot = Some(value);
    Ok(())
}

#[cfg(unix)]
fn split_flag_equals(arg: &OsString, prefix: &str) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bytes = arg.as_bytes();
    let rest = bytes.strip_prefix(prefix.as_bytes())?;
    if rest.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(rest)))
}

#[cfg(not(unix))]
fn split_flag_equals(arg: &OsString, prefix: &str) -> Option<PathBuf> {
    let rest = arg.to_str()?.strip_prefix(prefix)?;
    if rest.is_empty() {
        return None;
    }
    Some(PathBuf::from(rest))
}

/// Human-readable usage message for `--help` and CLI errors.
pub fn usage_text() -> &'static str {
    "Usage:\n  \
     rvisor-warden --control-socket <unix-socket-path> --blob-dir <dir> --exit-journal <file-path>\n  \
     rvisor-warden --run <elf-path> [--snapshot-roundtrip <blob-dir>] [-- <guest-args...>]\n  \
     rvisor-warden [--wire-version | --version | --help]\n"
}

/// Version banner printed for `--version`.
pub fn version_text() -> String {
    format!("rvisor-warden {}", env!("CARGO_PKG_VERSION"))
}

/// Wire protocol version line printed for `--wire-version`.
pub fn wire_version_text() -> String {
    format!(
        "protocol={PROTOCOL_VERSION} min_protocol={MIN_SUPPORTED_PROTOCOL_VERSION} record={RECORD_VERSION}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_control_socket_mode() {
        let cmd = parse_args([
            "--control-socket",
            "/tmp/w.sock",
            "--blob-dir=/tmp/blobs",
            "--exit-journal",
            "/tmp/exit.journal",
        ])
        .unwrap();
        assert_eq!(
            cmd,
            WardenCommand::ControlSocket(ControlSocketArgs {
                control_socket: PathBuf::from("/tmp/w.sock"),
                blob_dir: PathBuf::from("/tmp/blobs"),
                exit_journal: PathBuf::from("/tmp/exit.journal"),
            })
        );
    }

    #[test]
    fn parses_direct_run_mode_with_and_without_guest_args() {
        let bare = parse_args(["--run", "/bin/guest"]).unwrap();
        assert_eq!(
            bare,
            WardenCommand::DirectRun(DirectRunArgs {
                elf_path: PathBuf::from("/bin/guest"),
                snapshot_roundtrip_dir: None,
                guest_args: vec![],
            })
        );

        let with_args = parse_args([
            "--run=/bin/guest",
            "--snapshot-roundtrip=/tmp/snap-blobs",
            "--",
            "--gtest_filter=Read.*",
            "--control-socket",
            "literal",
        ])
        .unwrap();
        assert_eq!(
            with_args,
            WardenCommand::DirectRun(DirectRunArgs {
                elf_path: PathBuf::from("/bin/guest"),
                snapshot_roundtrip_dir: Some(PathBuf::from("/tmp/snap-blobs")),
                guest_args: vec![
                    OsString::from("--gtest_filter=Read.*"),
                    OsString::from("--control-socket"),
                    OsString::from("literal"),
                ],
            })
        );
    }

    #[test]
    fn parses_info_flags() {
        assert_eq!(parse_args(["--help"]).unwrap(), WardenCommand::Help);
        assert_eq!(parse_args(["-h"]).unwrap(), WardenCommand::Help);
        assert_eq!(parse_args(["--version"]).unwrap(), WardenCommand::Version);
        assert_eq!(parse_args(["-V"]).unwrap(), WardenCommand::Version);
        assert_eq!(
            parse_args(["--wire-version"]).unwrap(),
            WardenCommand::WireVersion
        );
    }

    #[test]
    fn rejects_invalid_flag_combinations() {
        assert!(parse_args(std::iter::empty::<&str>()).is_err());
        assert!(parse_args(["--control-socket", "/tmp/a.sock"]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--blob-dir", "/tmp/b"]).is_err());
        assert!(parse_args(["--snapshot-roundtrip", "/tmp/b"]).is_err());
        assert!(
            parse_args([
                "--run",
                "/bin/a",
                "--snapshot-roundtrip",
                "/tmp/b",
                "--snapshot-roundtrip",
                "/tmp/c"
            ])
            .is_err()
        );
        assert!(parse_args(["--", "foo"]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["--run"]).is_err());
        assert!(parse_args(["--run", ""]).is_err());
        assert!(parse_args(["--run", "/bin/a", "--run", "/bin/b"]).is_err());
    }
}
