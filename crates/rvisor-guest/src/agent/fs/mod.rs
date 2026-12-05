//! Direct sandbox filesystem CRUD, streaming I/O, Linux `inotify` watch, and
//! maintenance notice delivery for `rvisor-vivid-agent` (`#2893`, `#2903`).
//!
//! ## Streaming Write Reply Convention
//! - `FsRequest(WriteOpen)` replies `FsResponse(StreamOpened { stream_id })` on `corr_id`.
//! - `FsWriteChunk { finish: false }` appends bytes silently (replying `Msg::Error` only on
//!   failure, avoiding per-chunk round-trip stalls for pipelined uploads).
//! - `FsWriteChunk { finish: true }` flushes, applies `mode`, atomically renames into place
//!   (when `atomic = true`), removes the stream, and replies `FsResponse(Ok)` on `corr_id`.
//! - `FsWriteAbort { stream_id }` closes and unlinks any atomic temp file and replies
//!   `FsResponse(Ok)` (`-ENOENT` if `stream_id` is unknown).
//! - Any unfinished atomic write streams are aborted and unlinked when [`FsManager`] is
//!   shut down or dropped on session EOF.

pub(crate) mod ops;
pub(crate) mod watch;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::thread;

use rvisor_protocol::{
    MAX_FS_CHUNK_BYTES, RuntimeControlMessage as Msg, RuntimeFsRequest, RuntimeFsResponse,
    RuntimeMaintenanceKind, RuntimeMaintenanceNotice,
};

use super::{AgentError, FrameWriter};
use ops::{ERRNO_EINVAL, ERRNO_ENOENT, FsError, OpenWriteStream};
use watch::WatchManager;

/// Per-session coordinator for direct filesystem operations, write streams, and watches.
pub(crate) struct FsManager<'scope> {
    fs_root: Option<PathBuf>,
    next_stream_id: u64,
    write_streams: BTreeMap<u64, OpenWriteStream>,
    watches: WatchManager<'scope>,
}

impl<'scope> FsManager<'scope> {
    pub(crate) fn new(fs_root: Option<PathBuf>) -> Self {
        Self {
            watches: WatchManager::new(fs_root.clone()),
            fs_root,
            next_stream_id: 1,
            write_streams: BTreeMap::new(),
        }
    }

    fn alloc_stream_id(&mut self) -> u64 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.saturating_add(1);
        id
    }

    /// Dispatch a [`RuntimeFsRequest`] and write its reply frame(s) on `corr_id`.
    pub(crate) fn handle_request<'env, W: Write + Send>(
        &mut self,
        req: RuntimeFsRequest,
        ver: u16,
        corr_id: u64,
        writer: &'env FrameWriter<W>,
        scope: &'scope thread::Scope<'scope, 'env>,
    ) -> Result<(), AgentError> {
        let root = self.fs_root.as_deref();
        match req {
            RuntimeFsRequest::Stat {
                path,
                follow_symlinks,
                as_root: _,
            } => match ops::stat(root, &path, follow_symlinks) {
                Ok(st) => writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Stat(st))),
                Err(e) => writer.send_error(corr_id, e.code, e.message),
            },
            RuntimeFsRequest::Ls { path, as_root: _ } => match ops::ls(root, &path) {
                Ok(entries) => writer.send(
                    ver,
                    corr_id,
                    &Msg::FsResponse(RuntimeFsResponse::Entries(entries)),
                ),
                Err(e) => writer.send_error(corr_id, e.code, e.message),
            },
            RuntimeFsRequest::Mkdir {
                path,
                mode,
                parents,
                as_root: _,
            } => match ops::mkdir(root, &path, mode, parents) {
                Ok(()) => writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Ok)),
                Err(e) => writer.send_error(corr_id, e.code, e.message),
            },
            RuntimeFsRequest::Rm {
                path,
                recursive,
                force,
                as_root: _,
            } => match ops::rm(root, &path, recursive, force) {
                Ok(()) => writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Ok)),
                Err(e) => writer.send_error(corr_id, e.code, e.message),
            },
            RuntimeFsRequest::Mv {
                src,
                dst,
                replace,
                as_root: _,
            } => match ops::mv(root, &src, &dst, replace) {
                Ok(()) => writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Ok)),
                Err(e) => writer.send_error(corr_id, e.code, e.message),
            },
            RuntimeFsRequest::Read {
                path,
                offset,
                max_bytes,
                as_root: _,
            } => self.handle_read(&path, offset, max_bytes, ver, corr_id, writer),
            RuntimeFsRequest::WriteOpen {
                path,
                atomic,
                mode,
                create_parents,
                as_root: _,
            } => {
                let stream_id = self.alloc_stream_id();
                match OpenWriteStream::open(
                    self.fs_root.as_deref(),
                    &path,
                    atomic,
                    mode,
                    create_parents,
                    stream_id,
                ) {
                    Ok(stream) => {
                        self.write_streams.insert(stream_id, stream);
                        writer.send(
                            ver,
                            corr_id,
                            &Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }),
                        )
                    }
                    Err(e) => writer.send_error(corr_id, e.code, e.message),
                }
            }
            RuntimeFsRequest::WatchOpen {
                path,
                recursive,
                as_root: _,
            } => {
                let asked_in = writer.restore();
                match self.watches.open_watch(
                    &path,
                    recursive,
                    ver,
                    asked_in,
                    scope,
                    move |v, epoch, ev| {
                        writer
                            .send_asked_in(Some(epoch), v, 0, &Msg::FsWatchEvent(ev))
                            .is_ok()
                    },
                ) {
                    Ok(watch_id) => writer.send(
                        ver,
                        corr_id,
                        &Msg::FsResponse(RuntimeFsResponse::WatchOpened { watch_id }),
                    ),
                    Err(e) => writer.send_error(corr_id, e.code, e.message),
                }
            }
        }
    }

    fn handle_read<W: Write>(
        &mut self,
        path: &str,
        offset: u64,
        max_bytes: u64,
        ver: u16,
        corr_id: u64,
        writer: &FrameWriter<W>,
    ) -> Result<(), AgentError> {
        let mut file = match ops::open_read(self.fs_root.as_deref(), path, offset) {
            Ok(f) => f,
            Err(e) => return writer.send_error(corr_id, e.code, e.message),
        };
        let stream_id = self.alloc_stream_id();
        writer.send(
            ver,
            corr_id,
            &Msg::FsResponse(RuntimeFsResponse::StreamOpened { stream_id }),
        )?;

        let mut remaining = if max_bytes == 0 {
            None
        } else {
            Some(max_bytes)
        };
        let mut buf = vec![0u8; MAX_FS_CHUNK_BYTES];

        loop {
            let want = match remaining {
                Some(0) => {
                    return writer.send(
                        ver,
                        corr_id,
                        &Msg::FsDataChunk {
                            stream_id,
                            data: Vec::new(),
                            eof: true,
                        },
                    );
                }
                Some(rem) => (rem as usize).min(buf.len()),
                None => buf.len(),
            };

            match file.read(&mut buf[..want]) {
                Ok(0) => {
                    return writer.send(
                        ver,
                        corr_id,
                        &Msg::FsDataChunk {
                            stream_id,
                            data: Vec::new(),
                            eof: true,
                        },
                    );
                }
                Ok(n) => {
                    let eof = match remaining.as_mut() {
                        Some(rem) => {
                            *rem = rem.saturating_sub(n as u64);
                            *rem == 0
                        }
                        None => false,
                    };
                    writer.send(
                        ver,
                        corr_id,
                        &Msg::FsDataChunk {
                            stream_id,
                            data: buf[..n].to_vec(),
                            eof,
                        },
                    )?;
                    if eof {
                        return Ok(());
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let fs_err = FsError::from(err);
                    return writer.send_error(corr_id, fs_err.code, fs_err.message);
                }
            }
        }
    }

    /// Handle an incoming `FsWriteChunk`.
    pub(crate) fn handle_write_chunk<W: Write>(
        &mut self,
        stream_id: u64,
        data: Vec<u8>,
        finish: bool,
        ver: u16,
        corr_id: u64,
        writer: &FrameWriter<W>,
    ) -> Result<(), AgentError> {
        let Some(stream) = self.write_streams.get_mut(&stream_id) else {
            return writer.send_error(
                corr_id,
                ERRNO_ENOENT,
                format!("unknown write stream {stream_id}"),
            );
        };
        if let Err(e) = stream.write_chunk(&data) {
            if let Some(failed) = self.write_streams.remove(&stream_id) {
                failed.abort();
            }
            return writer.send_error(corr_id, e.code, e.message);
        }
        if finish {
            let stream = self
                .write_streams
                .remove(&stream_id)
                .expect("stream present");
            match stream.finish() {
                Ok(()) => writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Ok)),
                Err(e) => writer.send_error(corr_id, e.code, e.message),
            }
        } else {
            Ok(())
        }
    }

    /// Handle an incoming `FsWriteAbort`.
    pub(crate) fn handle_write_abort<W: Write>(
        &mut self,
        stream_id: u64,
        ver: u16,
        corr_id: u64,
        writer: &FrameWriter<W>,
    ) -> Result<(), AgentError> {
        match self.write_streams.remove(&stream_id) {
            Some(stream) => {
                stream.abort();
                writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Ok))
            }
            None => writer.send_error(
                corr_id,
                ERRNO_ENOENT,
                format!("unknown write stream {stream_id}"),
            ),
        }
    }

    /// Handle an incoming `FsWatchClose`.
    pub(crate) fn handle_watch_close<W: Write>(
        &mut self,
        watch_id: u64,
        ver: u16,
        corr_id: u64,
        writer: &FrameWriter<W>,
    ) -> Result<(), AgentError> {
        match self.watches.close_watch(watch_id) {
            Ok(()) => writer.send(ver, corr_id, &Msg::FsResponse(RuntimeFsResponse::Ok)),
            Err(e) => writer.send_error(corr_id, e.code, e.message),
        }
    }

    /// Detach all active watches (e.g. after a restore/clone replaces the host).
    pub(crate) fn detach_all_watches(&mut self) {
        self.watches.detach_all();
    }

    /// Abort unfinished write streams and shut down the `inotify` watcher thread cleanly.
    pub(crate) fn shutdown(&mut self) {
        self.write_streams.clear();
        self.watches.shutdown();
    }
}

/// Write a maintenance notice atomically to `path` in `<id> <kind> <grace_ms>[ <reason>]\n` format.
pub(crate) fn write_maintenance_notice(
    path: Option<&Path>,
    notice: &RuntimeMaintenanceNotice,
) -> Result<(), FsError> {
    notice
        .validate()
        .map_err(|e| FsError::errno(ERRNO_EINVAL, format!("invalid maintenance notice: {e}")))?;

    let Some(path) = path else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let kind = match notice.kind {
        RuntimeMaintenanceKind::Migrate => "migrate",
        RuntimeMaintenanceKind::Pause => "pause",
        RuntimeMaintenanceKind::Terminate => "terminate",
        RuntimeMaintenanceKind::Renumber => "renumber",
    };
    let content = match notice.reason.as_deref() {
        Some(reason) => format!("{} {} {} {}\n", notice.id, kind, notice.grace_ms, reason),
        None => format!("{} {} {}\n", notice.id, kind, notice.grace_ms),
    };
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
