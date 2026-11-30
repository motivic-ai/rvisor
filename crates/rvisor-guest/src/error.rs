//! Error types for the rvisor guest interface.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Errors returned by [`crate::GuestInterface`] and [`crate::EventWatcher`] operations.
#[derive(Debug)]
pub enum GuestError {
    /// The guest interface root directory (default `/run/rvisor`) does not exist
    /// or is not a directory, indicating the process is not running inside an
    /// rvisor sandbox.
    NotInsideSandbox {
        /// Path checked for the guest interface root.
        path: PathBuf,
    },

    /// A specific guest attribute file, metadata entry, or cgroup path was not found.
    NotFound {
        /// Missing file or directory path.
        path: PathBuf,
    },

    /// The operating system denied access to a guest or cgroup file (for example,
    /// a non-root process opening a privileged control file for writing).
    PermissionDenied {
        /// Path that rejected the access.
        path: PathBuf,
        /// Underlying OS error.
        source: io::Error,
    },

    /// A guest interface or cgroup file contained unexpected or malformed content.
    ParseError {
        /// Path of the file whose content failed to parse.
        path: PathBuf,
        /// 1-based line number where parsing failed, if applicable.
        line: Option<usize>,
        /// Human-readable description of the parse failure.
        message: String,
    },

    /// The warden or control plane rejected a transaction on `/run/rvisor/snapshot`
    /// or `/run/rvisor/fork` with a structured `error <message>` response.
    TransactionError {
        /// Path of the transaction file that returned the error.
        path: PathBuf,
        /// Human-readable error message returned by the warden.
        message: String,
    },

    /// The caller supplied an invalid key, request field, or parameter.
    InvalidInput {
        /// Human-readable description of the invalid argument.
        message: String,
    },

    /// A bounded wait elapsed without observing a change.
    Timeout {
        /// Duration elapsed before timing out.
        waited: Duration,
    },

    /// An unexpected I/O error occurred.
    Io {
        /// File path associated with the operation, if known.
        path: Option<PathBuf>,
        /// Underlying OS error.
        source: io::Error,
    },
}

impl GuestError {
    /// Returns `true` if this error indicates the process is outside an rvisor sandbox.
    pub fn is_not_inside_sandbox(&self) -> bool {
        matches!(self, Self::NotInsideSandbox { .. })
    }

    /// Returns `true` if a requested file or key was not found.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound { .. })
    }

    /// Returns `true` if access was denied by permissions.
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, Self::PermissionDenied { .. })
    }

    /// Returns `true` if file content failed to parse.
    pub fn is_parse_error(&self) -> bool {
        matches!(self, Self::ParseError { .. })
    }

    /// Returns `true` if the warden returned a structured transaction error.
    pub fn is_transaction_error(&self) -> bool {
        matches!(self, Self::TransactionError { .. })
    }

    /// Returns `true` if a bounded wait timed out.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }

    pub(crate) fn from_guest_io(guest_dir: &Path, path: PathBuf, err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                if !guest_dir.is_dir() {
                    Self::NotInsideSandbox {
                        path: guest_dir.to_path_buf(),
                    }
                } else {
                    Self::NotFound { path }
                }
            }
            io::ErrorKind::PermissionDenied => Self::PermissionDenied { path, source: err },
            _ => Self::Io {
                path: Some(path),
                source: err,
            },
        }
    }

    pub(crate) fn from_cgroup_io(path: PathBuf, err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound => Self::NotFound { path },
            io::ErrorKind::PermissionDenied => Self::PermissionDenied { path, source: err },
            _ => Self::Io {
                path: Some(path),
                source: err,
            },
        }
    }

    pub(crate) fn parse(
        path: impl Into<PathBuf>,
        line: Option<usize>,
        message: impl Into<String>,
    ) -> Self {
        Self::ParseError {
            path: path.into(),
            line,
            message: message.into(),
        }
    }

    pub(crate) fn transaction_error(path: impl Into<PathBuf>, message: impl Into<String>) -> Self {
        Self::TransactionError {
            path: path.into(),
            message: message.into(),
        }
    }

    pub(crate) fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput {
            message: message.into(),
        }
    }
}

impl fmt::Display for GuestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInsideSandbox { path } => write!(
                f,
                "not inside an rvisor sandbox: guest interface directory `{}` does not exist",
                path.display()
            ),
            Self::NotFound { path } => write!(f, "guest path not found: `{}`", path.display()),
            Self::PermissionDenied { path, source } => {
                write!(
                    f,
                    "permission denied accessing `{}`: {source}",
                    path.display()
                )
            }
            Self::ParseError {
                path,
                line: Some(line),
                message,
            } => write!(
                f,
                "failed to parse `{}` at line {line}: {message}",
                path.display()
            ),
            Self::ParseError {
                path,
                line: None,
                message,
            } => write!(f, "failed to parse `{}`: {message}", path.display()),
            Self::TransactionError { path, message } => {
                write!(f, "transaction error on `{}`: {message}", path.display())
            }
            Self::InvalidInput { message } => write!(f, "invalid input: {message}"),
            Self::Timeout { waited } => {
                write!(
                    f,
                    "timed out after {} ms waiting for event",
                    waited.as_millis()
                )
            }
            Self::Io {
                path: Some(path),
                source,
            } => write!(f, "I/O error on `{}`: {source}", path.display()),
            Self::Io { path: None, source } => write!(f, "I/O error: {source}"),
        }
    }
}

impl Error for GuestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PermissionDenied { source, .. } | Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
