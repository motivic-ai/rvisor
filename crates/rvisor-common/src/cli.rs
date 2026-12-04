//! Uniform daemon CLI parsing helpers built on `lexopt`.

use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;

pub use lexopt;

/// Error returned by CLI argument and config-file helpers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliError {
    /// Failed to parse a CLI value for a flag or argument.
    InvalidValue { flag: String, detail: String },
    /// Failed to read a secret or configuration file.
    Io { path: String, detail: String },
    /// Secret file was empty after trimming trailing newlines.
    EmptySecret(String),
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidValue { flag, detail } => {
                write!(f, "invalid value for {flag}: {detail}")
            }
            Self::Io { path, detail } => write!(f, "failed to read {path}: {detail}"),
            Self::EmptySecret(path) => write!(f, "secret file {path} is empty"),
        }
    }
}

impl std::error::Error for CliError {}

/// Storage durability mode shared across stateful rvisor daemons.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum DurabilityMode {
    /// Persist state to disk (`fsync`ed WAL / snapshots).
    Disk,
    /// Ephemeral in-memory storage (development and testing).
    Memory,
}

impl DurabilityMode {
    /// Parse `"disk"` or `"memory"` (case-insensitive).
    pub fn parse(input: &str) -> Result<Self, CliError> {
        if input.eq_ignore_ascii_case("disk") {
            Ok(Self::Disk)
        } else if input.eq_ignore_ascii_case("memory") {
            Ok(Self::Memory)
        } else {
            Err(CliError::InvalidValue {
                flag: "durability".to_owned(),
                detail: format!("expected 'disk' or 'memory', got {input:?}"),
            })
        }
    }
}

/// Parse a duration string with unit suffix (`ms`, `s`, `m`, `h`) into milliseconds.
pub fn parse_duration_ms(input: &str) -> Result<u64, CliError> {
    let trimmed = input.trim();
    let (num_str, mult) = if let Some(s) = trimmed.strip_suffix("ms") {
        (s, 1u64)
    } else if let Some(s) = trimmed.strip_suffix('s') {
        (s, 1_000u64)
    } else if let Some(s) = trimmed.strip_suffix('m') {
        (s, 60_000u64)
    } else if let Some(s) = trimmed.strip_suffix('h') {
        (s, 3_600_000u64)
    } else {
        return Err(CliError::InvalidValue {
            flag: "duration".to_owned(),
            detail: format!("missing unit suffix (ms/s/m/h) in {input:?}"),
        });
    };

    let n = num_str.parse::<u64>().map_err(|e| CliError::InvalidValue {
        flag: "duration".to_owned(),
        detail: format!("invalid integer in {input:?}: {e}"),
    })?;
    n.checked_mul(mult).ok_or_else(|| CliError::InvalidValue {
        flag: "duration".to_owned(),
        detail: format!("duration overflow in {input:?}"),
    })
}

/// Parse a `SocketAddr` (`IP:port`).
pub fn parse_socket_addr(input: &str) -> Result<SocketAddr, CliError> {
    input
        .parse::<SocketAddr>()
        .map_err(|e| CliError::InvalidValue {
            flag: "socket-addr".to_owned(),
            detail: format!("invalid socket address {input:?}: {e}"),
        })
}

/// Read a secret from `path`, trimming trailing `\r` and `\n` characters and rejecting empty files.
pub fn read_secret_file(path: &Path) -> Result<String, CliError> {
    let raw = fs::read_to_string(path).map_err(|e| CliError::Io {
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(CliError::EmptySecret(path.display().to_string()));
    }
    Ok(trimmed.to_owned())
}

/// Format a uniform daemon `--version` output line (`"<bin_name> <version_tag>"`).
pub fn format_version(bin_name: &str, version_tag: &str) -> String {
    format!("{bin_name} {version_tag}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durability_and_duration_parsing() {
        assert_eq!(DurabilityMode::parse("disk").unwrap(), DurabilityMode::Disk);
        assert_eq!(
            DurabilityMode::parse("MEMORY").unwrap(),
            DurabilityMode::Memory
        );
        assert!(DurabilityMode::parse("ram").is_err());

        assert_eq!(parse_duration_ms("250ms").unwrap(), 250);
        assert_eq!(parse_duration_ms("5s").unwrap(), 5_000);
        assert_eq!(parse_duration_ms("2m").unwrap(), 120_000);
        assert_eq!(parse_duration_ms("1h").unwrap(), 3_600_000);
        assert!(parse_duration_ms("10").is_err());
        assert!(parse_duration_ms("-5s").is_err());
    }

    #[test]
    fn socket_addr_secret_and_version() {
        let addr = parse_socket_addr("127.0.0.1:8080").unwrap();
        assert_eq!(addr.port(), 8080);
        assert!(parse_socket_addr("not-an-addr").is_err());

        let dir = tempfile::tempdir().unwrap();
        let secret_path = dir.path().join("token");
        fs::write(&secret_path, "s3cr3t\r\n").unwrap();
        assert_eq!(read_secret_file(&secret_path).unwrap(), "s3cr3t");

        let empty_path = dir.path().join("empty");
        fs::write(&empty_path, "\n").unwrap();
        assert!(matches!(
            read_secret_file(&empty_path),
            Err(CliError::EmptySecret(_))
        ));

        assert_eq!(format_version("rvisor-worker", "v1"), "rvisor-worker v1");
    }
}
