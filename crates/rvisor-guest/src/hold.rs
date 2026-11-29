//! Open-file-scoped RAII maintenance hold guard (`/run/rvisor/hold`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::GuestError;
use crate::maintenance::MaintenanceKind;

/// Registration parameters written when acquiring a hold on `<guest_dir>/hold`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoldRequest {
    /// Event kind to hold (for example `"migrate"`, `"pause"`, `"terminate"`, `"renumber"`).
    pub event_kind: String,
    /// Maximum time the warden should wait before proceeding, in milliseconds.
    pub max_ms: u64,
}

impl HoldRequest {
    /// Create a hold registration for an arbitrary event kind string and maximum duration in ms.
    pub fn new(event_kind: impl Into<String>, max_ms: u64) -> Self {
        Self {
            event_kind: event_kind.into(),
            max_ms,
        }
    }

    /// Create a hold registration for a typed [`MaintenanceKind`] and [`Duration`].
    ///
    /// Durations exceeding `u64::MAX` milliseconds are saturated to `u64::MAX`.
    pub fn for_kind(kind: MaintenanceKind, max_duration: Duration) -> Self {
        let max_ms = u64::try_from(max_duration.as_millis()).unwrap_or(u64::MAX);
        Self {
            event_kind: kind.as_str().to_owned(),
            max_ms,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), GuestError> {
        validate_single_token(&self.event_kind, "hold event_kind")
    }

    pub(crate) fn format_wire(&self) -> String {
        format!("{} {}\n", self.event_kind, self.max_ms)
    }
}

/// Active hold registration bound to an open descriptor on `<guest_dir>/hold`.
///
/// The hold remains registered for the lifetime of this guard. Call [`Self::ack`]
/// to acknowledge a specific maintenance event ID once the process is ready, and
/// drop the guard (or call [`Self::release`]) to close the descriptor and release
/// the hold automatically.
#[derive(Debug)]
pub struct HoldGuard {
    file: File,
    guest_dir: PathBuf,
    path: PathBuf,
    request: HoldRequest,
}

impl HoldGuard {
    pub(crate) fn acquire(
        guest_dir: PathBuf,
        path: PathBuf,
        request: HoldRequest,
    ) -> Result<Self, GuestError> {
        request.validate()?;

        let mut file = OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|e| GuestError::from_guest_io(&guest_dir, path.clone(), e))?;

        let wire = request.format_wire();
        file.write_all(wire.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| GuestError::from_guest_io(&guest_dir, path.clone(), e))?;

        Ok(Self {
            file,
            guest_dir,
            path,
            request,
        })
    }

    /// Return the registration parameters used to acquire this hold.
    pub fn request(&self) -> &HoldRequest {
        &self.request
    }

    /// Return the underlying `hold` file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acknowledge a maintenance event ID (`ack <id>`) on this open hold descriptor.
    pub fn ack(&mut self, event_id: &str) -> Result<(), GuestError> {
        validate_single_token(event_id, "hold event_id")?;
        let line = format!("ack {event_id}\n");
        self.file
            .write_all(line.as_bytes())
            .and_then(|()| self.file.flush())
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))
    }

    /// Explicitly flush and release the hold by closing the underlying file descriptor.
    pub fn release(mut self) -> Result<(), GuestError> {
        self.file
            .flush()
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, self.path.clone(), e))?;
        drop(self);
        Ok(())
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for HoldGuard {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        // Best-effort flush; closing `self.file` releases the open-file-scoped hold.
        let _ = self.file.flush();
    }
}

pub(crate) fn validate_single_token(value: &str, label: &str) -> Result<(), GuestError> {
    if value.is_empty() {
        return Err(GuestError::invalid_input(format!(
            "{label} must not be empty"
        )));
    }
    if value
        .chars()
        .any(|c| c.is_ascii_whitespace() || c.is_control())
    {
        return Err(GuestError::invalid_input(format!(
            "{label} must not contain whitespace or control characters"
        )));
    }
    Ok(())
}
