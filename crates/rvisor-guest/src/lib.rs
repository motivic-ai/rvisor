#![forbid(unsafe_code)]

//! Optional library and CLI helper for processes running inside an rvisor sandbox.
//!
//! The rvisor warden exposes an in-container pseudo-filesystem (default `/run/rvisor`,
//! overridable via `RVISOR_GUEST_DIR`) modeled on kernel attribute files, alongside
//! standard cgroup v2 resource limit files (default `/sys/fs/cgroup`, overridable
//! via `RVISOR_CGROUP_DIR`).
//!
//! # Example
//!
//! ```no_run
//! use std::time::Duration;
//! use rvisor_guest::{GuestInterface, HoldRequest};
//!
//! # fn main() -> Result<(), rvisor_guest::GuestError> {
//! let guest = GuestInterface::open_default()?;
//! let info = guest.sandbox_info()?;
//! println!("job={:?} cloned={}", info.job_id, info.events.cloned());
//!
//! let mut hold = guest.acquire_hold(HoldRequest::new("migrate", 5_000))?;
//! hold.ack("evt-1")?;
//! // Dropping `hold` closes the descriptor and releases the hold automatically.
//! # Ok(())
//! # }
//! ```

#[cfg(target_os = "linux")]
pub mod agent;
pub mod cgroup;
pub mod error;
pub mod events;
pub mod hold;
pub mod json;
pub mod maintenance;
pub mod meta;
pub mod signal;
pub mod transaction;
#[cfg(target_os = "linux")]
pub mod vivid_init;

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub use cgroup::{CgroupLimits, CpuMax, Limit};
pub use error::GuestError;
pub use events::{EventChange, EventDelta, EventWatcher, Events};
pub use hold::{HoldGuard, HoldRequest};
pub use maintenance::{MaintenanceEvent, MaintenanceKind};
pub use meta::{SandboxInfo, parse_job_id, parse_job_tier};
pub use rvisor_protocol::{BINARY_VERSION, BINARY_VERSION_TAG};
pub use signal::{
    SignalEvent, SignalRegistration, SignalTable, format_signal_batch, format_signal_command,
    validate_signal_spec,
};
pub use transaction::{ForkRequest, Role, SnapshotRequest, TransactionResult};

/// Default in-container path to the warden-served guest interface directory.
pub const DEFAULT_GUEST_DIR: &str = "/run/rvisor";

/// Default path to the cgroup v2 resource limit directory.
pub const DEFAULT_CGROUP_DIR: &str = "/sys/fs/cgroup";

/// Environment variable overriding [`DEFAULT_GUEST_DIR`].
pub const ENV_GUEST_DIR: &str = "RVISOR_GUEST_DIR";

/// Environment variable overriding [`DEFAULT_CGROUP_DIR`].
pub const ENV_CGROUP_DIR: &str = "RVISOR_CGROUP_DIR";

/// Handle to the in-sandbox guest interface and cgroup v2 directories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestInterface {
    guest_dir: PathBuf,
    cgroup_dir: PathBuf,
}

impl GuestInterface {
    /// Open the guest interface using `RVISOR_GUEST_DIR` / `RVISOR_CGROUP_DIR`
    /// (falling back to `/run/rvisor` and `/sys/fs/cgroup`), verifying that the
    /// guest interface directory exists.
    ///
    /// Returns [`GuestError::NotInsideSandbox`] if the guest directory is absent
    /// or not a directory.
    pub fn open_default() -> Result<Self, GuestError> {
        let iface = Self::from_env();
        iface.verify_sandbox_dir()?;
        Ok(iface)
    }

    /// Resolve guest and cgroup paths from environment variables (or defaults)
    /// without eagerly validating directory existence.
    pub fn from_env() -> Self {
        Self::from_env_with(|var| env::var_os(var))
    }

    pub(crate) fn from_env_with<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<std::ffi::OsString>,
    {
        let guest_dir = path_or_default(lookup(ENV_GUEST_DIR), DEFAULT_GUEST_DIR);
        let cgroup_dir = path_or_default(lookup(ENV_CGROUP_DIR), DEFAULT_CGROUP_DIR);
        Self {
            guest_dir,
            cgroup_dir,
        }
    }

    /// Construct a handle pointing at explicit guest and cgroup directories
    /// without eagerly validating directory existence.
    pub fn from_paths(guest_dir: impl Into<PathBuf>, cgroup_dir: impl Into<PathBuf>) -> Self {
        Self {
            guest_dir: guest_dir.into(),
            cgroup_dir: cgroup_dir.into(),
        }
    }

    /// Construct a handle pointing at explicit paths and eagerly verify that
    /// `guest_dir` exists as a directory.
    pub fn open(
        guest_dir: impl Into<PathBuf>,
        cgroup_dir: impl Into<PathBuf>,
    ) -> Result<Self, GuestError> {
        let iface = Self::from_paths(guest_dir, cgroup_dir);
        iface.verify_sandbox_dir()?;
        Ok(iface)
    }

    /// Return the configured guest interface root directory.
    pub fn guest_dir(&self) -> &Path {
        &self.guest_dir
    }

    /// Return the configured cgroup v2 root directory.
    pub fn cgroup_dir(&self) -> &Path {
        &self.cgroup_dir
    }

    /// Return `true` if `guest_dir` exists and is a directory.
    pub fn is_inside_sandbox(&self) -> bool {
        self.guest_dir.is_dir()
    }

    /// Verify that `guest_dir` exists and is an accessible directory.
    pub fn verify_sandbox_dir(&self) -> Result<(), GuestError> {
        match fs::metadata(&self.guest_dir) {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(GuestError::NotInsideSandbox {
                path: self.guest_dir.clone(),
            }),
            Err(err) => Err(GuestError::from_guest_io(
                &self.guest_dir,
                self.guest_dir.clone(),
                err,
            )),
        }
    }

    /// Read the current monotonic event counters from `<guest_dir>/events`.
    pub fn read_events(&self) -> Result<Events, GuestError> {
        let path = self.guest_dir.join("events");
        events::read_events_file(&self.guest_dir, &path)
    }

    /// Open an [`EventWatcher`] anchored at the current `<guest_dir>/events` snapshot.
    pub fn watch_events(&self) -> Result<EventWatcher, GuestError> {
        let path = self.guest_dir.join("events");
        EventWatcher::open(self.guest_dir.clone(), path)
    }

    /// Read active maintenance notices from `<guest_dir>/maintenance`.
    pub fn read_maintenance(&self) -> Result<Vec<MaintenanceEvent>, GuestError> {
        let path = self.guest_dir.join("maintenance");
        maintenance::read_maintenance_file(&self.guest_dir, &path)
    }

    /// Read active per-thread-group signal registrations from `<guest_dir>/signal`.
    pub fn read_signals(&self) -> Result<SignalTable, GuestError> {
        let path = self.guest_dir.join("signal");
        signal::read_signals_file(&self.guest_dir, &path)
    }

    /// Register or clear a catchable signal for `event` on `<guest_dir>/signal`.
    ///
    /// Accepts decimal `0`, `none`, `clear` (to unregister), decimal `1..=64`,
    /// standard signal names with or without `SIG` prefix, and `RTMIN` / `RTMIN+N`.
    /// Rejects uncatchable signals (`SIGKILL`, `SIGSTOP`) and invalid tokens.
    pub fn set_signal(&self, event: SignalEvent, signal: &str) -> Result<(), GuestError> {
        self.set_signals(&[(event, signal)])
    }

    /// Atomically apply a non-empty batch of `(event, signal)` updates to `<guest_dir>/signal`
    /// in a single write.
    pub fn set_signals(&self, updates: &[(SignalEvent, &str)]) -> Result<(), GuestError> {
        let path = self.guest_dir.join("signal");
        signal::write_signals_file(&self.guest_dir, &path, updates)
    }

    /// Clear any signal registration for `event` on `<guest_dir>/signal`.
    pub fn clear_signal(&self, event: SignalEvent) -> Result<(), GuestError> {
        self.set_signal(event, "clear")
    }

    /// Acquire an open-file-scoped hold guard on `<guest_dir>/hold`.
    ///
    /// Dropping the returned [`HoldGuard`] closes the file descriptor and
    /// releases the hold automatically.
    pub fn acquire_hold(&self, request: HoldRequest) -> Result<HoldGuard, GuestError> {
        let path = self.guest_dir.join("hold");
        HoldGuard::acquire(self.guest_dir.clone(), path, request)
    }

    /// Read a single metadata value from `<guest_dir>/meta/<key>`.
    pub fn read_meta(&self, key: &str) -> Result<String, GuestError> {
        meta::read_meta_file(&self.guest_dir, key)
    }

    /// Read all metadata key-value files under `<guest_dir>/meta/`.
    pub fn read_all_meta(&self) -> Result<BTreeMap<String, String>, GuestError> {
        meta::read_all_meta_dir(&self.guest_dir)
    }

    /// Read a combined [`SandboxInfo`] snapshot (`meta/*`, `events`, and `maintenance`).
    pub fn sandbox_info(&self) -> Result<SandboxInfo, GuestError> {
        self.verify_sandbox_dir()?;
        let meta = self.read_all_meta()?;
        let events = self.read_events()?;
        let maintenance = self.read_maintenance()?;
        Ok(SandboxInfo::new(meta, events, maintenance))
    }

    /// Trigger a snapshot transaction through `<guest_dir>/snapshot`.
    pub fn trigger_snapshot(
        &self,
        request: SnapshotRequest,
    ) -> Result<TransactionResult, GuestError> {
        let wire = request.format_wire()?;
        let path = self.guest_dir.join("snapshot");
        transaction::run_transaction_file(&self.guest_dir, &path, &wire)
    }

    /// Trigger a fork transaction through `<guest_dir>/fork`.
    pub fn trigger_fork(&self, request: ForkRequest) -> Result<TransactionResult, GuestError> {
        let wire = request.format_wire()?;
        let path = self.guest_dir.join("fork");
        transaction::run_transaction_file(&self.guest_dir, &path, &wire)
    }

    /// Read the sandbox lifetime attribute from `<guest_dir>/lifetime`.
    pub fn read_lifetime(&self) -> Result<String, GuestError> {
        let path = self.guest_dir.join("lifetime");
        meta::read_single_value_file(&self.guest_dir, &path)
    }

    /// Write a new sandbox lifetime attribute to `<guest_dir>/lifetime`.
    pub fn set_lifetime(&self, value: &str) -> Result<(), GuestError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(GuestError::invalid_input(
                "lifetime value must not be empty",
            ));
        }
        if trimmed
            .chars()
            .any(|c| c == '\n' || c == '\r' || c == '\0' || c.is_control())
        {
            return Err(GuestError::invalid_input(
                "lifetime value must not contain newlines or control characters",
            ));
        }

        let path = self.guest_dir.join("lifetime");
        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, path.clone(), e))?;

        let wire = format!("{trimmed}\n");
        file.write_all(wire.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, path, e))
    }

    /// Read the guest-reported load score from `<guest_dir>/load` (Issue #212).
    ///
    /// Used by `rvisor-infra-edge`'s `least_loaded_reported` service balancing policy:
    /// a lower numeric score indicates a less loaded replica.
    pub fn read_load_score(&self) -> Result<u64, GuestError> {
        let path = self.guest_dir.join("load");
        let raw = meta::read_single_value_file(&self.guest_dir, &path)?;
        raw.trim()
            .parse::<u64>()
            .map_err(|_| GuestError::ParseError {
                path,
                line: Some(1),
                message: format!("invalid load score `{raw}`: expected unsigned integer u64"),
            })
    }

    /// Write a guest-reported load score (`<score>\n`) to `<guest_dir>/load` (Issue #212).
    pub fn set_load_score(&self, score: u64) -> Result<(), GuestError> {
        self.verify_sandbox_dir()?;
        let path = self.guest_dir.join("load");
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, path.clone(), e))?;
        let wire = format!("{score}\n");
        file.write_all(wire.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| GuestError::from_guest_io(&self.guest_dir, path, e))
    }

    /// Read cgroup v2 resource limits and usage from `<cgroup_dir>`.
    pub fn read_cgroup_limits(&self) -> Result<CgroupLimits, GuestError> {
        CgroupLimits::read_from_dir(&self.cgroup_dir)
    }
}

fn path_or_default(value: Option<std::ffi::OsString>, default: &str) -> PathBuf {
    match value {
        Some(val) if !val.is_empty() => PathBuf::from(val),
        _ => PathBuf::from(default),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
    use std::path::Path;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use rvisor_protocol::{JobId, JobTier};

    use crate::cgroup::{CpuMax, Limit};
    use crate::events::Events;
    use crate::hold::HoldRequest;
    use crate::json::JsonValue;
    use crate::maintenance::{MaintenanceKind, parse_maintenance};
    use crate::meta::{parse_job_id, parse_job_tier};
    use crate::signal::{
        SignalEvent, SignalRegistration, SignalTable, format_signal_batch, format_signal_command,
        validate_signal_spec,
    };
    use crate::transaction::{
        ForkRequest, Role, SnapshotRequest, TransactionResult, execute_transaction_io,
    };
    use crate::{
        DEFAULT_CGROUP_DIR, DEFAULT_GUEST_DIR, ENV_CGROUP_DIR, ENV_GUEST_DIR, GuestError,
        GuestInterface,
    };

    #[test]
    fn env_resolution_defaults_and_overrides() {
        let defaults = GuestInterface::from_env_with(|_| None);
        assert_eq!(defaults.guest_dir(), Path::new(DEFAULT_GUEST_DIR));
        assert_eq!(defaults.cgroup_dir(), Path::new(DEFAULT_CGROUP_DIR));

        let empty_vars = GuestInterface::from_env_with(|_| Some(OsString::new()));
        assert_eq!(empty_vars.guest_dir(), Path::new(DEFAULT_GUEST_DIR));
        assert_eq!(empty_vars.cgroup_dir(), Path::new(DEFAULT_CGROUP_DIR));

        let custom = GuestInterface::from_env_with(|key| match key {
            ENV_GUEST_DIR => Some(OsString::from("/custom/rvisor")),
            ENV_CGROUP_DIR => Some(OsString::from("/custom/cgroup")),
            _ => None,
        });
        assert_eq!(custom.guest_dir(), Path::new("/custom/rvisor"));
        assert_eq!(custom.cgroup_dir(), Path::new("/custom/cgroup"));
    }

    #[test]
    fn events_parse_and_diff() {
        let p = Path::new("/run/rvisor/events");
        let e1 = Events::parse("cloned 1\nresumed 0\nmaintenance 2\n\nfuture_key 9\n", p)
            .expect("valid events");
        assert_eq!(e1.cloned(), 1);
        assert_eq!(e1.resumed(), 0);
        assert_eq!(e1.maintenance(), 2);
        assert_eq!(e1.get("future_key"), Some(9));
        assert_eq!(e1.len(), 4);

        let e2 = Events::parse(
            "cloned 3\nresumed 0\nmaintenance 2\nfuture_key 9\nbrand_new 4\nzero_new 0\n",
            p,
        )
        .expect("valid updated events");
        let delta = e2.diff(&e1);
        assert!(!delta.is_empty());
        assert_eq!(delta.cloned_delta(), 2);
        assert_eq!(delta.resumed_delta(), 0);
        assert_eq!(delta.maintenance_delta(), 0);
        assert_eq!(delta.changes.len(), 2);
        assert_eq!(delta.changes[0].key, "brand_new");
        assert_eq!(delta.changes[0].previous, 0);
        assert_eq!(delta.changes[0].current, 4);
        assert_eq!(delta.changes[1].key, "cloned");
        assert_eq!(delta.changes[1].previous, 1);
        assert_eq!(delta.changes[1].current, 3);
    }

    #[test]
    fn events_parse_rejects_malformed_lines() {
        let p = Path::new("/run/rvisor/events");
        for (input, expected_line) in [
            ("cloned\n", 1),
            ("cloned abc\n", 1),
            ("cloned -1\n", 1),
            ("cloned 1 extra\n", 1),
            ("cloned 1\ncloned 2\n", 2),
        ] {
            let err = Events::parse(input, p).unwrap_err();
            match err {
                GuestError::ParseError { line, .. } => assert_eq!(line, Some(expected_line)),
                other => panic!("expected ParseError for `{input:?}`, got {other:?}"),
            }
        }
    }

    #[test]
    fn maintenance_parse_known_unknown_and_malformed() {
        let p = Path::new("/run/rvisor/maintenance");
        assert!(parse_maintenance("   \n\n", p).unwrap().is_empty());

        let list = parse_maintenance(
            "m-1 migrate 30000\nm-2 pause 5000\nm-3 terminate 1500\nm-4 renumber 9000\nm-5 evacuate 4200\n",
            p,
        )
        .unwrap();
        assert_eq!(list.len(), 5);
        assert_eq!(list[0].kind, MaintenanceKind::Migrate);
        assert_eq!(list[0].remaining(), Duration::from_millis(30_000));
        assert_eq!(list[1].kind, MaintenanceKind::Pause);
        assert_eq!(list[2].kind, MaintenanceKind::Terminate);
        assert_eq!(list[3].kind, MaintenanceKind::Renumber);
        assert_eq!(list[4].kind, MaintenanceKind::Unknown("evacuate".into()));
        assert_eq!(list[4].kind.as_str(), "evacuate");

        for bad in [
            "only-id\n",
            "m-1 migrate\n",
            "m-1 migrate nope\n",
            "m-1 migrate 10 extra\n",
        ] {
            assert!(parse_maintenance(bad, p).unwrap_err().is_parse_error());
        }
    }

    #[test]
    fn hold_request_validation_and_formatting() {
        let req = HoldRequest::for_kind(MaintenanceKind::Terminate, Duration::from_millis(2500));
        assert_eq!(req.event_kind, "terminate");
        assert_eq!(req.max_ms, 2500);
        assert_eq!(req.format_wire(), "terminate 2500\n");
        assert!(req.validate().is_ok());

        for bad in ["", "two words", "bad\nline", "tab\tkind"] {
            let err = HoldRequest::new(bad, 1000).validate().unwrap_err();
            assert!(matches!(err, GuestError::InvalidInput { .. }));
        }
    }

    #[test]
    fn meta_helpers_and_path_traversal_rejection() {
        assert_eq!(parse_job_tier("on-demand"), Some(JobTier::OnDemand));
        assert_eq!(parse_job_tier("SPOT"), Some(JobTier::Spot));
        assert_eq!(parse_job_tier("batch"), Some(JobTier::Batch));
        assert_eq!(parse_job_tier("general"), None);

        assert_eq!(
            parse_job_id("job-003g00000000001a"),
            Some(JobId::new(7, 42))
        );
        assert_eq!(parse_job_id("7:42"), None);
        assert_eq!(parse_job_id("000a00000000000000ff"), None);
        assert_eq!(parse_job_id("sb-opaque-name"), None);

        let guest = GuestInterface::from_paths("/nonexistent-guest", "/nonexistent-cgroup");
        for bad_key in ["", ".", "..", "../events", "a/b", "a\\b", "nul\0byte"] {
            let err = guest.read_meta(bad_key).unwrap_err();
            assert!(matches!(err, GuestError::InvalidInput { .. }));
        }
    }

    #[test]
    fn transaction_request_and_response_parsing() {
        let snap = SnapshotRequest::with_mode("stop").option("label", "ckpt1");
        assert_eq!(
            snap.format_wire().unwrap(),
            "action snapshot\nmode stop\nlabel ckpt1\n"
        );
        let fork = ForkRequest::new().option("generation", "2");
        assert_eq!(fork.format_wire().unwrap(), "action fork\ngeneration 2\n");

        assert!(
            SnapshotRequest::with_mode("bad mode")
                .format_wire()
                .is_err()
        );
        assert!(ForkRequest::new().option("a=b", "c").format_wire().is_err());

        let p = Path::new("/run/rvisor/snapshot");
        let parsed = TransactionResult::parse(
            "role parent\nsnapshot_id snap-42\nmanifest_digest sha256:deadbeef\nepoch 7\n",
            p,
        )
        .unwrap();
        assert!(parsed.is_parent());
        assert!(!parsed.is_clone());
        assert_eq!(parsed.snapshot_id.as_deref(), Some("snap-42"));
        assert_eq!(parsed.manifest_digest.as_deref(), Some("sha256:deadbeef"));
        assert_eq!(parsed.extra.get("epoch").map(String::as_str), Some("7"));

        let kv = TransactionResult::parse("role=clone\nmanifest=0123abcd\n", p).unwrap();
        assert!(kv.is_clone());
        assert_eq!(kv.manifest_digest.as_deref(), Some("0123abcd"));

        let bare = TransactionResult::parse("clone\n", p).unwrap();
        assert_eq!(bare.role, Role::Clone);

        for bad in [
            "",
            "snapshot_id snap-1\n",
            "role child\n",
            "role parent\nrole clone\n",
            "not-a-role\n",
            "role parent extra\n",
            "error\n",
            "error=\n",
        ] {
            assert!(
                TransactionResult::parse(bad, p)
                    .unwrap_err()
                    .is_parse_error()
            );
        }
    }

    #[test]
    fn transaction_structured_error_and_guestfs_wire_compatibility() {
        let fork_path = Path::new("/run/rvisor/fork");
        let err =
            TransactionResult::parse("error fork requires control plane\n", fork_path).unwrap_err();
        assert!(err.is_transaction_error());
        match &err {
            GuestError::TransactionError { path, message } => {
                assert_eq!(path, fork_path);
                assert_eq!(message, "fork requires control plane");
            }
            other => panic!("expected TransactionError, got {other:?}"),
        }
        assert_eq!(
            err.to_string(),
            "transaction error on `/run/rvisor/fork`: fork requires control plane"
        );

        let eq_err =
            TransactionResult::parse("error=snapshot refused by policy\n", fork_path).unwrap_err();
        match eq_err {
            GuestError::TransactionError { path, message } => {
                assert_eq!(path, fork_path);
                assert_eq!(message, "snapshot refused by policy");
            }
            other => panic!("expected TransactionError, got {other:?}"),
        }

        let single_eq_err = TransactionResult::parse("error=unsupported\n", fork_path).unwrap_err();
        match single_eq_err {
            GuestError::TransactionError { message, .. } => assert_eq!(message, "unsupported"),
            other => panic!("expected TransactionError, got {other:?}"),
        }

        // Exact wire output of `rvisor-warden-guestfs::TxResponse::format_wire` when an error is set
        // (includes the leading `role parent` line followed by `error <message>`).
        let role_then_err = TransactionResult::parse(
            "role parent\nerror fork requires control plane\n",
            fork_path,
        )
        .unwrap_err();
        assert!(role_then_err.is_transaction_error());
        match role_then_err {
            GuestError::TransactionError { path, message } => {
                assert_eq!(path, fork_path);
                assert_eq!(message, "fork requires control plane");
            }
            other => panic!("expected TransactionError, got {other:?}"),
        }

        // Tab-separated `error\t<message>` wire form.
        let tab_err =
            TransactionResult::parse("error\tsnapshot refused by policy\n", fork_path).unwrap_err();
        assert!(tab_err.is_transaction_error());
        match tab_err {
            GuestError::TransactionError { path, message } => {
                assert_eq!(path, fork_path);
                assert_eq!(message, "snapshot refused by policy");
            }
            other => panic!("expected TransactionError, got {other:?}"),
        }

        // Full round-trip of every line format `rvisor-warden-guestfs::TxResponse::format_wire` emits.
        let wire = "\
role clone\n\
snapshot_id snap-001\n\
manifest_digest 0123456789abcdef\n\
job_id job-001g00000000001a\n\
epoch 5\n\
error_code 0\n";
        let parsed = TransactionResult::parse(wire, Path::new("/run/rvisor/snapshot"))
            .expect("guestfs wire format must parse");
        assert_eq!(parsed.role, Role::Clone);
        assert!(parsed.is_clone());
        assert_eq!(parsed.snapshot_id.as_deref(), Some("snap-001"));
        assert_eq!(parsed.manifest_digest.as_deref(), Some("0123456789abcdef"));
        assert_eq!(parsed.job_id(), Some("job-001g00000000001a"));
        assert_eq!(parsed.extra.get("epoch").map(String::as_str), Some("5"));
        assert_eq!(
            parsed.extra.get("error_code").map(String::as_str),
            Some("0")
        );

        let parent_only = TransactionResult::parse("role parent\n", Path::new("/run/rvisor/fork"))
            .expect("minimal parent response");
        assert!(parent_only.is_parent());
        assert_eq!(parent_only.job_id(), None);
        assert_eq!(parent_only.snapshot_id, None);
        assert_eq!(parent_only.manifest_digest, None);
    }

    /// Blocking channel-backed mock simulating a warden transaction file where
    /// `write` submits the request and `read` blocks until the warden replies.
    struct BlockingTransactionStream {
        req_tx: mpsc::Sender<Vec<u8>>,
        resp_rx: mpsc::Receiver<Vec<u8>>,
        written: Vec<u8>,
        response: Option<Cursor<Vec<u8>>>,
        non_seekable: bool,
    }

    impl Write for BlockingTransactionStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if !self.written.is_empty() {
                let payload = std::mem::take(&mut self.written);
                self.req_tx
                    .send(payload)
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "responder dropped"))?;
            }
            Ok(())
        }
    }

    impl Seek for BlockingTransactionStream {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            if self.non_seekable {
                return Err(io::Error::new(io::ErrorKind::NotSeekable, "illegal seek"));
            }
            if let Some(cur) = &mut self.response {
                cur.seek(pos)
            } else {
                Ok(0)
            }
        }
    }

    impl Read for BlockingTransactionStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.response.is_none() {
                let bytes = self
                    .resp_rx
                    .recv()
                    .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "no reply"))?;
                self.response = Some(Cursor::new(bytes));
            }
            self.response.as_mut().unwrap().read(buf)
        }
    }

    #[test]
    fn blocking_transaction_round_trip_parent_and_clone() {
        for (non_seekable, reply, expected_role) in [
            (
                false,
                "role parent\nsnapshot_id snap-99\nmanifest_digest 00112233\n",
                Role::Parent,
            ),
            (true, "role clone\nmanifest_digest aabbccdd\n", Role::Clone),
        ] {
            let (req_tx, req_rx) = mpsc::channel();
            let (resp_tx, resp_rx) = mpsc::channel();

            let responder = thread::spawn(move || {
                let received = req_rx.recv().expect("request received");
                let text = String::from_utf8(received).expect("utf-8 request");
                assert!(text.contains("action snapshot\n"));
                assert!(text.contains("mode durable\n"));
                thread::sleep(Duration::from_millis(15));
                resp_tx.send(reply.as_bytes().to_vec()).expect("send reply");
            });

            let mut stream = BlockingTransactionStream {
                req_tx,
                resp_rx,
                written: Vec::new(),
                response: None,
                non_seekable,
            };

            let wire = SnapshotRequest::with_mode("durable").format_wire().unwrap();
            let result = execute_transaction_io(
                &mut stream,
                &wire,
                Path::new("/run/rvisor"),
                Path::new("/run/rvisor/snapshot"),
            )
            .expect("transaction succeeds");

            responder.join().expect("responder thread exits cleanly");
            assert_eq!(result.role, expected_role);
            assert!(result.extra.is_empty());
        }
    }

    #[test]
    fn cgroup_limit_and_cpu_max_parsing() {
        assert_eq!("max".parse::<Limit>().unwrap(), Limit::Max);
        assert!(Limit::Max.is_max());
        assert_eq!(Limit::Max.value(), None);
        assert_eq!("65536".parse::<Limit>().unwrap(), Limit::Value(65_536));
        assert_eq!(Limit::Value(65_536).value(), Some(65_536));
        assert!("invalid".parse::<Limit>().is_err());

        let p = Path::new("/sys/fs/cgroup/cpu.max");
        let finite = CpuMax::parse("250000 100000\n", p).unwrap();
        assert_eq!(finite.quota_us, Limit::Value(250_000));
        assert_eq!(finite.period_us, 100_000);
        assert_eq!(finite.cpu_cores(), Some(2.5));

        let unthrottled = CpuMax::parse("max 100000\n", p).unwrap();
        assert_eq!(unthrottled.quota_us, Limit::Max);
        assert_eq!(unthrottled.cpu_cores(), None);

        for bad in [
            "",
            "max\n",
            "10000 0\n",
            "10000 nope\n",
            "max 100000 extra\n",
        ] {
            assert!(CpuMax::parse(bad, p).unwrap_err().is_parse_error());
        }
    }

    #[test]
    fn json_escaping_and_formatting() {
        let mut map = BTreeMap::new();
        map.insert("a".to_owned(), 1u64);
        let obj = JsonValue::Object(vec![
            (
                "text".into(),
                JsonValue::str("quote:\" slash:\\ nl:\n ctrl:\u{0001}"),
            ),
            ("num".into(), JsonValue::Number(42)),
            ("flag".into(), JsonValue::Bool(true)),
            ("none".into(), JsonValue::Null),
            (
                "arr".into(),
                JsonValue::Array(vec![JsonValue::Number(1), JsonValue::Number(2)]),
            ),
        ]);
        let compact = obj.to_compact_string();
        assert_eq!(
            compact,
            r#"{"text":"quote:\" slash:\\ nl:\n ctrl:\u0001","num":42,"flag":true,"none":null,"arr":[1,2]}"#
        );
        let pretty = obj.to_pretty_string();
        assert!(pretty.contains("\n  \"num\": 42"));
    }

    #[test]
    fn signal_spec_validation_matches_guestfs() {
        // Clear / unregister tokens
        for tok in ["0", "none", "NONE", "clear", "Clear"] {
            assert_eq!(validate_signal_spec(tok).unwrap(), 0, "token={tok}");
        }

        // Standard names with/without SIG prefix and case-insensitivity
        for (tok, expected) in [
            ("SIGHUP", 1),
            ("hup", 1),
            ("SIGINT", 2),
            ("SIGABRT", 6),
            ("IOT", 6),
            ("SIGUSR1", 10),
            ("usr1", 10),
            ("SIGUSR2", 12),
            ("SIGTERM", 15),
            ("16", 16),
            ("SIGCHLD", 17),
            ("CLD", 17),
            ("SIGCONT", 18),
            ("SIGTSTP", 20),
            ("SIGWINCH", 28),
            ("SIGIO", 29),
            ("POLL", 29),
            ("SIGPWR", 30),
            ("SIGSYS", 31),
            ("RTMIN", 32),
            ("SIGRTMIN", 32),
            ("RTMIN+0", 32),
            ("SIGRTMIN+5", 37),
            ("rtmin+32", 64),
            ("1", 1),
            ("10", 10),
            ("64", 64),
        ] {
            assert_eq!(validate_signal_spec(tok).unwrap(), expected, "token={tok}");
        }

        // Rejected: uncatchable, out-of-range, empty, whitespace/control, unknown
        for bad in [
            "",
            " ",
            "SIGUSR1\n",
            "SIGUSR1\0",
            "SIG USR1",
            "SIGKILL",
            "KILL",
            "kill",
            "9",
            "SIGSTOP",
            "STOP",
            "stop",
            "19",
            "-1",
            "65",
            "999",
            "RTMIN+33",
            "RTMIN-1",
            "RTMIN+-1",
            "RTMIN++1",
            "RTMIN+",
            "RTMIN+abc",
            "SIGNOPE",
            "STKFLT",
        ] {
            let err = validate_signal_spec(bad).unwrap_err();
            assert!(
                matches!(err, GuestError::InvalidInput { .. }),
                "expected InvalidInput for `{bad:?}`, got {err:?}"
            );
        }
    }

    #[test]
    fn signal_formatting_and_table_parsing() {
        assert_eq!(
            format_signal_command(SignalEvent::Maintenance, "SIGUSR1").unwrap(),
            "maintenance SIGUSR1\n"
        );
        assert_eq!(
            format_signal_batch(&[
                (SignalEvent::Cloned, "10"),
                (SignalEvent::Resumed, "RTMIN+2"),
                (SignalEvent::Maintenance, "clear"),
            ])
            .unwrap(),
            "cloned 10\nresumed RTMIN+2\nmaintenance clear\n"
        );
        assert!(matches!(
            format_signal_batch(&[]).unwrap_err(),
            GuestError::InvalidInput { .. }
        ));
        assert!(matches!(
            format_signal_batch(&[
                (SignalEvent::Cloned, "SIGUSR1"),
                (SignalEvent::Maintenance, "SIGKILL"),
            ])
            .unwrap_err(),
            GuestError::InvalidInput { .. }
        ));

        let p = Path::new("/run/rvisor/signal");
        let empty = SignalTable::parse("", p).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.to_json().to_compact_string(), "{}");

        let table = SignalTable::parse("cloned 10\nresumed 34\nmaintenance 12\n", p).unwrap();
        assert_eq!(table.len(), 3);
        assert_eq!(table.get(SignalEvent::Cloned), Some(10));
        assert_eq!(table.get(SignalEvent::Resumed), Some(34));
        assert_eq!(table.get(SignalEvent::Maintenance), Some(12));
        assert_eq!(
            table.entries(),
            vec![
                SignalRegistration {
                    event: SignalEvent::Cloned,
                    signo: 10,
                },
                SignalRegistration {
                    event: SignalEvent::Resumed,
                    signo: 34,
                },
                SignalRegistration {
                    event: SignalEvent::Maintenance,
                    signo: 12,
                },
            ]
        );
        assert_eq!(
            table.to_json().to_compact_string(),
            r#"{"cloned":10,"resumed":34,"maintenance":12}"#
        );

        for (bad, expected_line) in [
            ("cloned\n", 1),
            ("cloned 10 extra\n", 1),
            ("unknown 10\n", 1),
            ("cloned abc\n", 1),
            ("cloned 0\n", 1),
            ("cloned 9\n", 1),
            ("cloned 19\n", 1),
            ("cloned 65\n", 1),
            ("cloned 10\ncloned 12\n", 2),
        ] {
            let err = SignalTable::parse(bad, p).unwrap_err();
            match err {
                GuestError::ParseError { line, .. } => assert_eq!(line, Some(expected_line)),
                other => panic!("expected ParseError for `{bad:?}`, got {other:?}"),
            }
        }
    }
}
