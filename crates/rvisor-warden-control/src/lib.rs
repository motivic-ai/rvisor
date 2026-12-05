#![forbid(unsafe_code)]

//! Warden control listening socket protocol, lifecycle handling, atomic exit
//! journal, and monotonic lease fence helper.
//!
//! A warden binds one listening Unix domain socket (`--control-socket <path>`)
//! and **never** connects out; the worker connects to it and speaks framed
//! [`RuntimeControlMessage`] frames using [`FrameHeader`].

pub mod cgroup;
pub mod error;
pub mod frame;
pub mod journal;
pub mod layout;
pub mod lease;
pub mod server;
pub mod version;

pub use cgroup::{
    CgroupError, DEFAULT_CGROUP_V2_MOUNT, GUEST_SUBGROUP_NAME, HostCgroupLimit, HostCgroupSnapshot,
    HostCpuMax, HostMemoryEvents, HostPsiMetrics, HostPsiWindow, MAX_CGROUP_FILE_BYTES,
    NestedJobCgroupLayout, WARDEN_SUBGROUP_NAME, attach_pid_to_guest_cgroup, job_cgroup_dir_name,
    parse_proc_self_cgroup_v2, read_bounded_cgroup_file, read_cgroup_pids,
};
pub use error::{ControlError, FrameError, error_codes};
pub use frame::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};
pub use journal::ExitJournal;
pub use layout::{
    WARDEN_CONTROL_SOCKET_NAME, WARDEN_EXIT_JOURNAL_NAME, WARDEN_NIC_DIR_NAME,
    WARDEN_ROOT_EXPORT_NAME, WARDEN_STAGING_DIR_NAME, WardenJobDir, format_job_dir_name,
    parse_job_dir_name,
};
pub use lease::LeaseFence;
pub use rvisor_protocol::{
    ExitReason, ExitRecord, FrameHeader, RuntimeControlMessage, RuntimeExecOutputSlice,
    RuntimeExecStart, RuntimeExecState, RuntimeExecStatus, RuntimeExecStreamEvent,
    RuntimeExecStreamKind, RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsRequest,
    RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent, RuntimeFsWatchEventKind,
    RuntimeMaintenanceKind, RuntimeMaintenanceNotice, RuntimeSnapshot, RuntimeSnapshotCommitted,
    RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeStatus, RuntimeTerminate, WireError,
};
pub use server::{
    ControlCommand, ControlHandle, PendingRollback, RollbackCommitted, RollbackReply,
    RollbackRequest, WardenControlConfig, WardenControlServer, Wave4FsDiffCommand,
    Wave4FsDiffEntry, Wave4FsDiffRequest, Wave4FsDiffResult,
};
pub use version::{
    WARDEN_BINARY_VERSION, WARDEN_BINARY_VERSION_TAG, check_minimum_warden_build,
    parse_binary_version_tag,
};
