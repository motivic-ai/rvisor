//! Direct sandbox filesystem CRUD, streaming I/O, and watch control-socket dispatch (`#2893`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_protocol::{
    MAX_FS_CHUNK_BYTES, MAX_FS_DIR_ENTRIES, RuntimeControlMessage, RuntimeFsDirEntry,
    RuntimeFsFileKind, RuntimeFsRequest, RuntimeFsResponse, RuntimeFsStat, RuntimeFsWatchEvent,
    RuntimeFsWatchEventKind,
};
use rvisor_warden_control::ControlHandle;

use crate::direct_fs::{
    DirectDirEntry, DirectFileKind, DirectFsOptions, DirectMkdirOptions, DirectMvOptions,
    DirectRmOptions, DirectStat, DirectWatchOptions, DirectWriteOptions, FsWatchEvent,
    FsWatchEventKind, FsWatchSubscription, SandboxReadStream, SeekFrom, WatchRecvError,
};
use crate::runtime::RunningSandbox;

use super::{
    ActiveWatch, MAX_WAVE3_ERROR_BYTES, Wave3ControlState, errno_code, send_unary_reply,
    truncate_error, try_acquire_slot,
};

/// Maximum concurrent open filesystem write streams per sandbox.
pub(crate) const MAX_ACTIVE_FS_STREAMS: usize = 64;

/// Maximum concurrent filesystem read streaming threads per sandbox.
pub(crate) const MAX_ACTIVE_FS_READERS: usize = 64;

/// Maximum concurrent active filesystem watches per sandbox.
pub(crate) const MAX_ACTIVE_FS_WATCHES: usize = 64;

/// Poll interval used by `warden-fs-watch` threads so stop/shutdown signals are observed promptly.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(100);

struct WatchExitGuard {
    exited: Arc<AtomicBool>,
}

impl Drop for WatchExitGuard {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
    }
}

#[inline]
pub(crate) const fn convert_file_kind(kind: DirectFileKind) -> RuntimeFsFileKind {
    match kind {
        DirectFileKind::Regular => RuntimeFsFileKind::Regular,
        DirectFileKind::Directory => RuntimeFsFileKind::Directory,
        DirectFileKind::Symlink => RuntimeFsFileKind::Symlink,
        DirectFileKind::Fifo => RuntimeFsFileKind::Fifo,
        DirectFileKind::CharDev => RuntimeFsFileKind::CharDev,
        DirectFileKind::BlockDev => RuntimeFsFileKind::BlockDev,
        DirectFileKind::Socket => RuntimeFsFileKind::Socket,
        DirectFileKind::Other => RuntimeFsFileKind::Other,
    }
}

pub(crate) fn convert_stat(st: DirectStat) -> RuntimeFsStat {
    RuntimeFsStat {
        kind: convert_file_kind(st.kind),
        size: st.size,
        mode: st.mode,
        uid: st.uid,
        gid: st.gid,
        nlink: st.nlink,
        ino: st.ino,
        atime_ns: st.atime_ns,
        mtime_ns: st.mtime_ns,
        ctime_ns: st.ctime_ns,
        symlink_target: st.symlink_target,
    }
}

pub(crate) fn convert_dir_entry(entry: DirectDirEntry) -> RuntimeFsDirEntry {
    RuntimeFsDirEntry {
        name: entry.name,
        kind: convert_file_kind(entry.kind),
        ino: entry.ino,
        size: entry.size,
        mode: entry.mode,
        mtime_ns: entry.mtime_ns,
    }
}

#[inline]
pub(crate) const fn convert_watch_event_kind(kind: FsWatchEventKind) -> RuntimeFsWatchEventKind {
    match kind {
        FsWatchEventKind::Created => RuntimeFsWatchEventKind::Created,
        FsWatchEventKind::Modified => RuntimeFsWatchEventKind::Modified,
        FsWatchEventKind::Deleted => RuntimeFsWatchEventKind::Deleted,
        FsWatchEventKind::Renamed => RuntimeFsWatchEventKind::Renamed,
        FsWatchEventKind::AttrChanged => RuntimeFsWatchEventKind::AttrChanged,
        FsWatchEventKind::Overflow => RuntimeFsWatchEventKind::Overflow,
    }
}

pub(crate) fn convert_watch_event(watch_id: u64, ev: FsWatchEvent) -> RuntimeFsWatchEvent {
    RuntimeFsWatchEvent {
        watch_id,
        seq: ev.seq,
        kind: convert_watch_event_kind(ev.kind),
        path: ev.path,
        old_path: ev.old_path,
        is_dir: ev.is_dir,
    }
}

fn reply_fs_errno(
    server: &ControlHandle,
    client_id: u64,
    correlation_id: u64,
    op: &str,
    errno: Errno,
) {
    let msg = format!(
        "fs {op}: {}",
        std::io::Error::from_raw_os_error(errno.raw())
    );
    let _ = server.reply_error(
        client_id,
        correlation_id,
        errno_code(errno),
        truncate_error(&msg, MAX_WAVE3_ERROR_BYTES),
    );
}

pub(crate) fn handle_fs_request(
    sandbox: &RunningSandbox,
    server: &ControlHandle,
    state: &mut Wave3ControlState,
    request: RuntimeFsRequest,
    client_id: u64,
    correlation_id: u64,
) {
    let direct_fs = sandbox.direct_fs();
    match request {
        RuntimeFsRequest::Stat {
            path,
            follow_symlinks,
            as_root,
        } => {
            let opts = DirectFsOptions { as_root };
            let res = if follow_symlinks {
                direct_fs.stat(&path, opts)
            } else {
                direct_fs.lstat(&path, opts)
            };
            match res {
                Ok(st) => {
                    send_unary_reply(
                        server,
                        client_id,
                        correlation_id,
                        &RuntimeControlMessage::FsResponse(RuntimeFsResponse::Stat(convert_stat(
                            st,
                        ))),
                    );
                }
                Err(errno) => reply_fs_errno(server, client_id, correlation_id, "stat", errno),
            }
        }
        RuntimeFsRequest::Ls { path, as_root } => {
            match direct_fs.ls(&path, DirectFsOptions { as_root }) {
                Ok(entries) => {
                    if entries.len() > MAX_FS_DIR_ENTRIES {
                        let _ = server.reply_error(
                            client_id,
                            correlation_id,
                            errno_code(Errno::E2BIG),
                            format!(
                                "fs ls: directory has {} entries, exceeding protocol limit {MAX_FS_DIR_ENTRIES}",
                                entries.len()
                            ),
                        );
                        return;
                    }
                    let wire_entries = entries.into_iter().map(convert_dir_entry).collect();
                    send_unary_reply(
                        server,
                        client_id,
                        correlation_id,
                        &RuntimeControlMessage::FsResponse(RuntimeFsResponse::Entries(
                            wire_entries,
                        )),
                    );
                }
                Err(errno) => reply_fs_errno(server, client_id, correlation_id, "ls", errno),
            }
        }
        RuntimeFsRequest::Mkdir {
            path,
            mode,
            parents,
            as_root,
        } => match direct_fs.mkdir(
            &path,
            DirectMkdirOptions {
                mode,
                parents,
                as_root,
            },
        ) {
            Ok(()) => {
                let _ = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok),
                );
            }
            Err(errno) => reply_fs_errno(server, client_id, correlation_id, "mkdir", errno),
        },
        RuntimeFsRequest::Rm {
            path,
            recursive,
            force,
            as_root,
        } => match direct_fs.rm(
            &path,
            DirectRmOptions {
                recursive,
                force,
                as_root,
            },
        ) {
            Ok(()) => {
                let _ = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok),
                );
            }
            Err(errno) => reply_fs_errno(server, client_id, correlation_id, "rm", errno),
        },
        RuntimeFsRequest::Mv {
            src,
            dst,
            replace,
            as_root,
        } => match direct_fs.mv(&src, &dst, DirectMvOptions { replace, as_root }) {
            Ok(()) => {
                let _ = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok),
                );
            }
            Err(errno) => reply_fs_errno(server, client_id, correlation_id, "mv", errno),
        },
        RuntimeFsRequest::Read {
            path,
            offset,
            max_bytes,
            as_root,
        } => {
            let Some(slot) = try_acquire_slot(&state.active_fs_readers, MAX_ACTIVE_FS_READERS)
            else {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    errno_code(Errno::EMFILE),
                    "too many active filesystem read streams",
                );
                return;
            };
            let mut stream = match direct_fs.open_read(&path, DirectFsOptions { as_root }) {
                Ok(s) => s,
                Err(errno) => {
                    reply_fs_errno(server, client_id, correlation_id, "read", errno);
                    return;
                }
            };
            if offset > 0
                && let Err(errno) = stream.seek(SeekFrom::Start(offset))
            {
                reply_fs_errno(server, client_id, correlation_id, "seek", errno);
                return;
            }
            let stream_id = state.alloc_stream_id();
            let sent = server.send_client_message(
                client_id,
                correlation_id,
                &RuntimeControlMessage::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }),
            );
            if !matches!(sent, Ok(true)) {
                return;
            }
            let bg_server = server.clone();
            let shutdown = Arc::clone(&state.shutdown);
            match thread::Builder::new()
                .name("warden-fs-read".into())
                .spawn(move || {
                    let _slot = slot;
                    pump_read_stream(
                        &bg_server,
                        &shutdown,
                        &mut stream,
                        stream_id,
                        max_bytes,
                        client_id,
                        correlation_id,
                    );
                }) {
                Ok(handle) => state.push_bg_thread(handle),
                Err(err) => {
                    let _ = server.reply_error(
                        client_id,
                        correlation_id,
                        errno_code(Errno::EAGAIN),
                        truncate_error(
                            &format!("failed to spawn fs read thread: {err}"),
                            MAX_WAVE3_ERROR_BYTES,
                        ),
                    );
                }
            }
        }
        RuntimeFsRequest::WriteOpen {
            path,
            atomic,
            mode,
            create_parents,
            as_root,
        } => {
            state.prune_disconnected_write_streams(server);
            if state.write_streams.len() >= MAX_ACTIVE_FS_STREAMS {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    errno_code(Errno::EMFILE),
                    "too many active filesystem write streams",
                );
                return;
            }
            let stream = match direct_fs.open_write(
                &path,
                DirectWriteOptions {
                    atomic,
                    mode,
                    create_parents,
                    as_root,
                },
            ) {
                Ok(s) => s,
                Err(errno) => {
                    reply_fs_errno(server, client_id, correlation_id, "write open", errno);
                    return;
                }
            };
            let stream_id = state.alloc_stream_id();
            state.write_streams.insert((client_id, stream_id), stream);
            let sent = server.send_client_message(
                client_id,
                correlation_id,
                &RuntimeControlMessage::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }),
            );
            if !matches!(sent, Ok(true)) {
                state.write_streams.remove(&(client_id, stream_id));
            }
        }
        RuntimeFsRequest::WatchOpen {
            path,
            recursive,
            as_root,
        } => {
            state.prune_exited_watches();
            if state.watches.len() >= MAX_ACTIVE_FS_WATCHES {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    errno_code(Errno::EMFILE),
                    "too many active filesystem watches",
                );
                return;
            }
            let sub = match direct_fs.watch(
                &path,
                DirectWatchOptions {
                    recursive,
                    as_root,
                    ..Default::default()
                },
            ) {
                Ok(s) => s,
                Err(errno) => {
                    reply_fs_errno(server, client_id, correlation_id, "watch", errno);
                    return;
                }
            };
            let watch_id = state.alloc_watch_id();
            let sent = server.send_client_message(
                client_id,
                correlation_id,
                &RuntimeControlMessage::FsResponse(RuntimeFsResponse::WatchOpened { watch_id }),
            );
            if !matches!(sent, Ok(true)) {
                return;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let exited = Arc::new(AtomicBool::new(false));
            let bg_stop = Arc::clone(&stop);
            let bg_exited = Arc::clone(&exited);
            let bg_shutdown = Arc::clone(&state.shutdown);
            let bg_server = server.clone();
            match thread::Builder::new()
                .name("warden-fs-watch".into())
                .spawn(move || {
                    let _guard = WatchExitGuard { exited: bg_exited };
                    pump_watch_stream(
                        &bg_server,
                        &bg_stop,
                        &bg_shutdown,
                        sub,
                        watch_id,
                        client_id,
                        correlation_id,
                    );
                }) {
                Ok(handle) => {
                    state
                        .watches
                        .insert((client_id, watch_id), ActiveWatch { stop, exited });
                    state.push_bg_thread(handle);
                }
                Err(err) => {
                    let _ = server.reply_error(
                        client_id,
                        correlation_id,
                        errno_code(Errno::EAGAIN),
                        truncate_error(
                            &format!("failed to spawn fs watch thread: {err}"),
                            MAX_WAVE3_ERROR_BYTES,
                        ),
                    );
                }
            }
        }
    }
}

pub(crate) fn handle_fs_write_chunk(
    server: &ControlHandle,
    state: &mut Wave3ControlState,
    stream_id: u64,
    data: Vec<u8>,
    finish: bool,
    client_id: u64,
    correlation_id: u64,
) {
    let key = (client_id, stream_id);
    if !data.is_empty() {
        let write_res = match state.write_streams.get_mut(&key) {
            Some(stream) => stream.write_all_bytes(&data),
            None => {
                let _ = server.reply_error(
                    client_id,
                    correlation_id,
                    errno_code(Errno::EBADF),
                    "unknown write stream",
                );
                return;
            }
        };
        if let Err(errno) = write_res {
            // Dropping the stream cleans up any uncommitted atomic temporary file.
            state.write_streams.remove(&key);
            reply_fs_errno(server, client_id, correlation_id, "write", errno);
            return;
        }
    } else if !state.write_streams.contains_key(&key) {
        let _ = server.reply_error(
            client_id,
            correlation_id,
            errno_code(Errno::EBADF),
            "unknown write stream",
        );
        return;
    }

    if finish {
        let Some(stream) = state.write_streams.remove(&key) else {
            let _ = server.reply_error(
                client_id,
                correlation_id,
                errno_code(Errno::EBADF),
                "unknown write stream",
            );
            return;
        };
        match stream.finish() {
            Ok(()) => {
                let _ = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsResponse(RuntimeFsResponse::Ok),
                );
            }
            Err(errno) => reply_fs_errno(server, client_id, correlation_id, "write finish", errno),
        }
    }
}

pub(crate) fn handle_fs_write_abort(state: &mut Wave3ControlState, stream_id: u64, client_id: u64) {
    state.write_streams.remove(&(client_id, stream_id));
}

pub(crate) fn handle_fs_watch_close(state: &mut Wave3ControlState, watch_id: u64, client_id: u64) {
    if let Some(watch) = state.watches.remove(&(client_id, watch_id)) {
        watch.stop.store(true, Ordering::Release);
    }
}

fn pump_read_stream(
    server: &ControlHandle,
    shutdown: &AtomicBool,
    stream: &mut SandboxReadStream,
    stream_id: u64,
    max_bytes: u64,
    client_id: u64,
    correlation_id: u64,
) {
    let mut remaining = if max_bytes == 0 {
        None
    } else {
        Some(max_bytes)
    };
    let mut buf = vec![0u8; MAX_FS_CHUNK_BYTES];
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let want = match remaining {
            Some(0) => {
                let _ = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsDataChunk {
                        stream_id,
                        data: Vec::new(),
                        eof: true,
                    },
                );
                break;
            }
            Some(rem) => (rem as usize).min(MAX_FS_CHUNK_BYTES),
            None => MAX_FS_CHUNK_BYTES,
        };
        match stream.read_chunk(&mut buf[..want]) {
            Ok(0) => {
                let _ = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsDataChunk {
                        stream_id,
                        data: Vec::new(),
                        eof: true,
                    },
                );
                break;
            }
            Ok(n) => {
                let eof = if let Some(rem) = remaining.as_mut() {
                    *rem = rem.saturating_sub(n as u64);
                    *rem == 0
                } else {
                    false
                };
                let sent = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsDataChunk {
                        stream_id,
                        data: buf[..n].to_vec(),
                        eof,
                    },
                );
                if eof || !matches!(sent, Ok(true)) {
                    break;
                }
            }
            Err(errno) => {
                reply_fs_errno(server, client_id, correlation_id, "read", errno);
                break;
            }
        }
    }
}

fn pump_watch_stream(
    server: &ControlHandle,
    stop: &AtomicBool,
    shutdown: &AtomicBool,
    sub: FsWatchSubscription,
    watch_id: u64,
    client_id: u64,
    correlation_id: u64,
) {
    loop {
        if stop.load(Ordering::Acquire) || shutdown.load(Ordering::Acquire) {
            break;
        }
        match sub.recv_timeout(WATCH_POLL_INTERVAL) {
            Ok(ev) => {
                let wire_ev = convert_watch_event(watch_id, ev);
                let sent = server.send_client_message(
                    client_id,
                    correlation_id,
                    &RuntimeControlMessage::FsWatchEvent(wire_ev),
                );
                if !matches!(sent, Ok(true)) {
                    break;
                }
            }
            Err(WatchRecvError::Timeout) => {
                if !server.is_client_connected(client_id) {
                    break;
                }
            }
            Err(WatchRecvError::Disconnected) => break,
        }
    }
}
