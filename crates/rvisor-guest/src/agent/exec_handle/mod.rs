//! Unified managed `ExecHandle` support for `rvisor-vivid-agent` (`#2894`).

mod manager;
mod output_ring;

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use rvisor_protocol::{FrameHeader, RuntimeControlMessage as Msg, RuntimeExecStart};

pub(super) use manager::ManagedExecManager;
use manager::{ERRNO_EAGAIN, ExecStreamReceiver};

use super::{AgentConfig, AgentError, FrameWriter, SlotGuard};

/// Scoped dispatch context for managed `ExecHandle` control frames inside [`super::serve_on`].
pub(super) struct ExecDispatch<'scope, 'env, W> {
    pub(super) config: &'scope AgentConfig,
    pub(super) writer: &'scope FrameWriter<W>,
    pub(super) manager: &'scope ManagedExecManager,
    pub(super) active_streams: &'scope AtomicUsize,
    pub(super) scope: &'scope thread::Scope<'scope, 'env>,
}

impl<'scope, W: Write + Send> ExecDispatch<'scope, '_, W> {
    /// Handle `Msg::ExecStart`, replying with `ExecStarted` (or `Error`) and optionally
    /// spawning a scoped live stream pump under the same correlation ID.
    pub(super) fn handle_start(
        &self,
        hdr: FrameHeader,
        req: RuntimeExecStart,
        handles: &mut Vec<thread::ScopedJoinHandle<'scope, ()>>,
    ) -> Result<(), AgentError> {
        let started = match self.manager.start(req, self.config) {
            Ok(s) => s,
            Err((code, message)) => {
                return self.writer.send_error(hdr.correlation_id, code, message);
            }
        };
        let asked_in = self.writer.restore();
        self.writer.send(
            hdr.version,
            hdr.correlation_id,
            &Msg::ExecStarted {
                exec_id: started.exec_id,
                pid: started.pid,
            },
        )?;
        if let Some(rx) = started.stream {
            self.spawn_stream_pump(started.exec_id, rx, asked_in, hdr, handles)?;
        }
        Ok(())
    }

    /// Handle `Msg::ExecPoll`.
    pub(super) fn handle_poll(&self, hdr: FrameHeader, exec_id: u64) -> Result<(), AgentError> {
        match self.manager.poll(exec_id) {
            Ok(status) => {
                self.writer
                    .send(hdr.version, hdr.correlation_id, &Msg::ExecStatus(status))
            }
            Err((code, message)) => self.writer.send_error(hdr.correlation_id, code, message),
        }
    }

    /// Handle `Msg::ExecOutput`.
    pub(super) fn handle_output(
        &self,
        hdr: FrameHeader,
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: u32,
    ) -> Result<(), AgentError> {
        match self
            .manager
            .output(exec_id, stdout_offset, stderr_offset, max_bytes)
        {
            Ok(slice) => self.writer.send(
                hdr.version,
                hdr.correlation_id,
                &Msg::ExecOutputSlice(slice),
            ),
            Err((code, message)) => self.writer.send_error(hdr.correlation_id, code, message),
        }
    }

    /// Handle `Msg::ExecKill`.
    pub(super) fn handle_kill(
        &self,
        hdr: FrameHeader,
        exec_id: u64,
        signo: i32,
    ) -> Result<(), AgentError> {
        match self.manager.kill(exec_id, signo) {
            Ok(()) => self
                .writer
                .send(hdr.version, hdr.correlation_id, &Msg::ExecKillAck),
            Err((code, message)) => self.writer.send_error(hdr.correlation_id, code, message),
        }
    }

    /// Handle `Msg::ExecSubscribe`, spawning a scoped stream pump under `hdr.correlation_id`.
    pub(super) fn handle_subscribe(
        &self,
        hdr: FrameHeader,
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        handles: &mut Vec<thread::ScopedJoinHandle<'scope, ()>>,
    ) -> Result<(), AgentError> {
        let rx = match self
            .manager
            .subscribe(exec_id, stdout_offset, stderr_offset)
        {
            Ok(rx) => rx,
            Err((code, message)) => {
                return self.writer.send_error(hdr.correlation_id, code, message);
            }
        };
        let asked_in = self.writer.restore();
        self.spawn_stream_pump(exec_id, rx, asked_in, hdr, handles)
    }

    fn spawn_stream_pump(
        &self,
        exec_id: u64,
        mut rx: ExecStreamReceiver,
        asked_in: u64,
        hdr: FrameHeader,
        handles: &mut Vec<thread::ScopedJoinHandle<'scope, ()>>,
    ) -> Result<(), AgentError> {
        reap_finished(handles);
        let writer = self.writer;
        let active_streams = self.active_streams;
        let reply_ver = hdr.version;
        let corr_id = hdr.correlation_id;
        active_streams.fetch_add(1, Ordering::AcqRel);
        match thread::Builder::new()
            .name(format!("vivid-exec-sub-{exec_id}-{corr_id}"))
            .spawn_scoped(self.scope, move || {
                let _stream_guard = SlotGuard(active_streams);
                while let Some(ev) = rx.recv() {
                    let frame = Msg::ExecStreamEvent(ev);
                    if writer
                        .send_asked_in(Some(asked_in), reply_ver, corr_id, &frame)
                        .is_err()
                    {
                        break;
                    }
                }
            }) {
            Ok(h) => {
                handles.push(h);
                Ok(())
            }
            Err(_) => {
                active_streams.fetch_sub(1, Ordering::Release);
                self.writer.send_error(
                    corr_id,
                    ERRNO_EAGAIN,
                    "could not start exec stream pump".into(),
                )
            }
        }
    }
}

pub(super) fn reap_finished(handles: &mut Vec<thread::ScopedJoinHandle<'_, ()>>) {
    let mut i = 0;
    while i < handles.len() {
        if handles[i].is_finished() {
            let _ = handles.swap_remove(i).join();
        } else {
            i += 1;
        }
    }
}
