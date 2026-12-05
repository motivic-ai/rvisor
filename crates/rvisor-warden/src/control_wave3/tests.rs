//! Unit tests for Wave 3A control-socket wire conversions, error-code mappings,
//! and bounded state management.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::{
    MAX_EXEC_ERROR_LEN, MAX_EXEC_OUTPUT_BYTES, MAX_EXEC_STREAM_CHUNK_BYTES, RuntimeExec,
    RuntimeExecStart, RuntimeExecState, RuntimeExecStreamEvent, RuntimeExecStreamKind,
    RuntimeFsFileKind, RuntimeFsWatchEventKind, RuntimeMaintenanceKind,
};
use rvisor_warden_guestfs::MaintenanceKind;

use crate::direct_fs::{
    DirectDirEntry, DirectFileKind, DirectStat, FsWatchEvent, FsWatchEventKind,
};
use crate::exec::{
    ExecError, ExecId, ExecOutputSlice, ExecOutputStream, ExecStartOptions, ExecState, ExecStatus,
    ExecStreamEvent,
};

use super::exec::{
    build_start_options, convert_exec_output_slice, convert_exec_state, convert_exec_status,
    convert_stream_events, effective_exec_output_max_bytes, exec_error_code,
};
use super::fs::{convert_dir_entry, convert_file_kind, convert_stat, convert_watch_event};
use super::maintenance::convert_maintenance_kind;
use super::{Wave3ControlState, errno_code, truncate_error, try_acquire_slot};

#[test]
fn maintenance_kind_conversion_covers_all_variants() {
    assert_eq!(
        convert_maintenance_kind(RuntimeMaintenanceKind::Migrate),
        MaintenanceKind::Migrate
    );
    assert_eq!(
        convert_maintenance_kind(RuntimeMaintenanceKind::Pause),
        MaintenanceKind::Pause
    );
    assert_eq!(
        convert_maintenance_kind(RuntimeMaintenanceKind::Terminate),
        MaintenanceKind::Terminate
    );
    assert_eq!(
        convert_maintenance_kind(RuntimeMaintenanceKind::Renumber),
        MaintenanceKind::Renumber
    );
}

#[test]
fn exec_error_codes_match_negative_posix_errnos() {
    assert_eq!(exec_error_code(&ExecError::NotFound(ExecId::new(1))), -2);
    assert_eq!(
        exec_error_code(&ExecError::InvalidArgument("bad".into())),
        -22
    );
    assert_eq!(exec_error_code(&ExecError::TooManyActive), -16);
    assert_eq!(exec_error_code(&ExecError::Busy), -16);
    assert_eq!(exec_error_code(&ExecError::SandboxExited), -3);
    assert_eq!(exec_error_code(&ExecError::TimedOut), -110);
    assert_eq!(exec_error_code(&ExecError::Errno(Errno::EACCES)), -13);
    assert_eq!(errno_code(Errno::EOPNOTSUPP), -95);
}

#[test]
fn exec_start_options_maps_detached_timeout_and_default_buffer() {
    let base_exec = RuntimeExec {
        argv: vec!["/bin/true".into()],
        env: vec![],
        workdir: None,
        timeout_ms: 4_500,
    };

    let attached = build_start_options(&RuntimeExecStart {
        exec: base_exec.clone(),
        detached: false,
        stream: true,
        max_output_buffer_bytes: 0,
        stdin: None,
    });
    assert!(!attached.detached);
    assert_eq!(attached.timeout, Some(Duration::from_millis(4_500)));
    assert_eq!(
        attached.max_output_buffer_bytes,
        ExecStartOptions::default().max_output_buffer_bytes
    );

    let detached = build_start_options(&RuntimeExecStart {
        exec: base_exec,
        detached: true,
        stream: false,
        max_output_buffer_bytes: 65_536,
        stdin: None,
    });
    assert!(detached.detached);
    assert_eq!(detached.timeout, None);
    assert_eq!(detached.max_output_buffer_bytes, 65_536);
}

#[test]
fn exec_status_output_and_stream_event_conversions() {
    let long_msg = "x".repeat(MAX_EXEC_ERROR_LEN + 256);
    let state = convert_exec_state(ExecState::Failed {
        code: -5,
        message: long_msg,
    });
    match state {
        RuntimeExecState::Failed { code, message } => {
            assert_eq!(code, -5);
            assert!(message.len() <= MAX_EXEC_ERROR_LEN);
            assert!(message.ends_with("..."));
        }
        other => panic!("unexpected state: {other:?}"),
    }

    let status = convert_exec_status(ExecStatus {
        id: ExecId::new(42),
        state: ExecState::Running { pid: 101 },
        stdout_bytes: 12,
        stderr_bytes: 34,
        stdout_dropped_bytes: 2,
        stderr_dropped_bytes: 4,
    });
    assert_eq!(status.exec_id, 42);
    assert_eq!(status.state, RuntimeExecState::Running { pid: 101 });
    assert_eq!(status.stdout_bytes, 12);
    assert_eq!(status.stderr_bytes, 34);
    assert_eq!(status.stdout_dropped_bytes, 2);
    assert_eq!(status.stderr_dropped_bytes, 4);

    let slice = convert_exec_output_slice(
        42,
        ExecOutputSlice {
            stdout: b"out".to_vec(),
            stdout_offset: 1,
            stdout_next_offset: 4,
            stderr: b"err".to_vec(),
            stderr_offset: 0,
            stderr_next_offset: 3,
            done: true,
        },
    );
    assert_eq!(slice.exec_id, 42);
    assert_eq!(slice.stdout, b"out");
    assert_eq!(slice.stderr, b"err");
    assert!(slice.done);

    let mut events = Vec::new();
    let big = vec![0xAB; MAX_EXEC_STREAM_CHUNK_BYTES + 17];
    let done = convert_stream_events(
        42,
        ExecStreamEvent::Chunk {
            stream: ExecOutputStream::Stdout,
            offset: 100,
            data: big,
        },
        &mut events,
    );
    assert!(!done);
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0],
        RuntimeExecStreamEvent::Chunk {
            exec_id: 42,
            stream: RuntimeExecStreamKind::Stdout,
            offset: 100,
            data: vec![0xAB; MAX_EXEC_STREAM_CHUNK_BYTES],
        }
    );
    assert_eq!(
        events[1],
        RuntimeExecStreamEvent::Chunk {
            exec_id: 42,
            stream: RuntimeExecStreamKind::Stdout,
            offset: 100 + MAX_EXEC_STREAM_CHUNK_BYTES as u64,
            data: vec![0xAB; 17],
        }
    );

    events.clear();
    let done = convert_stream_events(
        42,
        ExecStreamEvent::Exited {
            exit_code: 0,
            signal: None,
        },
        &mut events,
    );
    assert!(done);
    assert_eq!(
        events,
        vec![RuntimeExecStreamEvent::Done {
            exec_id: 42,
            state: RuntimeExecState::Exited {
                exit_code: 0,
                signal: None,
            },
        }]
    );
}

#[test]
fn fs_stat_dir_entry_and_watch_conversions() {
    assert_eq!(
        convert_file_kind(DirectFileKind::Regular),
        RuntimeFsFileKind::Regular
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::Directory),
        RuntimeFsFileKind::Directory
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::Symlink),
        RuntimeFsFileKind::Symlink
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::Fifo),
        RuntimeFsFileKind::Fifo
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::CharDev),
        RuntimeFsFileKind::CharDev
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::BlockDev),
        RuntimeFsFileKind::BlockDev
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::Socket),
        RuntimeFsFileKind::Socket
    );
    assert_eq!(
        convert_file_kind(DirectFileKind::Other),
        RuntimeFsFileKind::Other
    );

    let st = convert_stat(DirectStat {
        kind: DirectFileKind::Symlink,
        size: 12,
        mode: 0o120777,
        uid: 1000,
        gid: 1000,
        nlink: 1,
        ino: 99,
        atime_ns: 1,
        mtime_ns: 2,
        ctime_ns: 3,
        symlink_target: Some("/bin/busybox".into()),
    });
    assert_eq!(st.kind, RuntimeFsFileKind::Symlink);
    assert_eq!(st.symlink_target.as_deref(), Some("/bin/busybox"));

    let entry = convert_dir_entry(DirectDirEntry {
        name: "hello.txt".into(),
        kind: DirectFileKind::Regular,
        ino: 7,
        size: 5,
        mode: 0o100644,
        mtime_ns: 123,
    });
    assert_eq!(entry.name, "hello.txt");
    assert_eq!(entry.kind, RuntimeFsFileKind::Regular);

    let ev = convert_watch_event(
        5,
        FsWatchEvent {
            seq: 11,
            kind: FsWatchEventKind::Renamed,
            path: "/tmp/b".into(),
            old_path: Some("/tmp/a".into()),
            is_dir: false,
        },
    );
    assert_eq!(ev.watch_id, 5);
    assert_eq!(ev.seq, 11);
    assert_eq!(ev.kind, RuntimeFsWatchEventKind::Renamed);
    assert_eq!(ev.path, "/tmp/b");
    assert_eq!(ev.old_path.as_deref(), Some("/tmp/a"));
    assert!(!ev.is_dir);
}

#[test]
fn wave3_state_allocates_monotonic_ids_and_truncates_utf8_cleanly() {
    let mut state = Wave3ControlState::new();
    assert_eq!(state.alloc_stream_id(), 1);
    assert_eq!(state.alloc_stream_id(), 2);
    assert_eq!(state.alloc_watch_id(), 1);
    assert_eq!(state.alloc_watch_id(), 2);

    let truncated = truncate_error("héllo world", 7);
    assert!(truncated.len() <= 7);
    assert!(truncated.ends_with("..."));
}

#[test]
fn exec_output_zero_max_bytes_defaults_and_concurrency_slot_bounds_and_releases() {
    assert_eq!(effective_exec_output_max_bytes(0), MAX_EXEC_OUTPUT_BYTES);
    assert_eq!(effective_exec_output_max_bytes(128), 128);
    assert_eq!(
        effective_exec_output_max_bytes(u32::MAX),
        MAX_EXEC_OUTPUT_BYTES
    );

    let counter = Arc::new(AtomicUsize::new(0));
    let s1 = try_acquire_slot(&counter, 2).expect("slot 1");
    let s2 = try_acquire_slot(&counter, 2).expect("slot 2");
    assert!(try_acquire_slot(&counter, 2).is_none());
    drop(s1);
    let s3 = try_acquire_slot(&counter, 2).expect("slot 3 after drop");
    drop((s2, s3));
    assert_eq!(counter.load(Ordering::Acquire), 0);
}
