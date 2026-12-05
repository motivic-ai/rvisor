//! Transparent guest-frame multiplexer between `WardenControlServer` clients and
//! `rvisor-vivid-agent`.
//!
//! Remaps `(client_id, client_correlation_id) <-> agent_corr_id` (monotonic starting at `2`,
//! since `Client::hello` uses `1` and `0` is reserved for unsolicited agent frames), tracks
//! single-reply, streaming (`ExecStart(stream=true)`, `ExecSubscribe`, `FsRequest::Read`),
//! write-stream (`FsWriteChunk`, `FsWriteAbort`), and watch (`FsRequest::WatchOpen`,
//! `FsWatchEvent`, `FsWatchClose`) lifecycles, and preserves legacy serialized `Exec` timeout
//! semantics.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use rvisor_protocol::{
    WardenControlMessage as Msg, WardenExec, WardenExecResult, WardenExecStart,
    WardenExecStreamEvent, WardenFsRequest, WardenFsResponse, WardenMaintenanceNotice,
};

use super::answers::{Answers, Destination};
use super::outbound::{OutboundFrame, OutboundSender, Priority, PushError};

// Allow the guest to kill and reap a timed-out child, drain its pipes (50 ms in the agent)
// and transfer the bounded result over virtio, even when the vCPU is briefly descheduled.
pub(super) const RESULT_MARGIN: Duration = Duration::from_secs(1);

// Cap non-final `FsWriteChunk` correlation IDs tracked per stream so multi-gigabyte uploads
// keep O(1) memory per stream while still routing recent chunk errors back to the client.
const MAX_TRACKED_WRITE_CHUNKS_PER_STREAM: usize = 64;
// Cap poisoned write stream IDs remembered after outbound overflow so memory stays bounded.
const MAX_ABORTED_WRITE_STREAMS: usize = 256;

const ERRNO_EIO: i32 = -5;
const ERRNO_EAGAIN: i32 = -11;
const ERRNO_ETIMEDOUT: i32 = -110;

/// Guest-owned control command forwarded through [`GuestMux`] (excluding legacy `Exec`,
/// which has its own admission deadline and serialized queue).
pub(super) enum GuestCommand {
    NotifyMaintenance(WardenMaintenanceNotice),
    ExecStart(WardenExecStart),
    ExecPoll {
        exec_id: u64,
    },
    ExecOutput {
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
        max_bytes: u32,
    },
    ExecKill {
        exec_id: u64,
        signo: i32,
    },
    ExecSubscribe {
        exec_id: u64,
        stdout_offset: u64,
        stderr_offset: u64,
    },
    FsRequest(WardenFsRequest),
    FsWriteChunk {
        stream_id: u64,
        data: Vec<u8>,
        finish: bool,
    },
    FsWriteAbort {
        stream_id: u64,
    },
    FsWatchClose {
        watch_id: u64,
    },
}

#[derive(Clone, Copy)]
struct PendingExec {
    dest: Destination,
    deadline: Instant,
}

impl PendingExec {
    fn timed_out(self, answers: &Answers<'_, '_>) {
        answers.exec(
            self.dest,
            WardenExecResult::Failed {
                code: ERRNO_ETIMEDOUT,
                message: "guest agent exec result timed out".into(),
            },
        );
    }
}

#[derive(Clone, Copy)]
struct ActiveExec {
    agent_id: u64,
    pending: PendingExec,
}

#[derive(Clone, Copy)]
struct Route {
    dest: Destination,
    kind: RouteKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RouteKind {
    Single,
    ExecStartStreaming,
    ExecStream,
    FsRead,
    FsWatchOpen,
    FsWriteChunkNonFinal { stream_id: u64 },
    FsWriteFinish { stream_id: u64 },
    FsWriteAbort { stream_id: u64 },
    FsWatchClose { watch_id: u64 },
}

pub(super) struct GuestMux {
    outbound: OutboundSender,
    next_id: u64,
    exec_queue: VecDeque<(PendingExec, WardenExec)>,
    active_exec: Option<ActiveExec>,
    routes: HashMap<u64, Route>,
    watches: HashMap<u64, u64>,
    write_stream_chunks: HashMap<u64, VecDeque<u64>>,
    aborted_write_streams: VecDeque<u64>,
}

impl GuestMux {
    pub fn new(outbound: OutboundSender) -> Self {
        Self::with_initial_id(outbound, 2) // `Client::hello` uses correlation id 1; 0 is unsolicited.
    }

    pub fn with_initial_id(outbound: OutboundSender, initial_id: u64) -> Self {
        Self {
            outbound,
            next_id: initial_id.max(2),
            exec_queue: VecDeque::new(),
            active_exec: None,
            routes: HashMap::new(),
            watches: HashMap::new(),
            write_stream_chunks: HashMap::new(),
            aborted_write_streams: VecDeque::new(),
        }
    }

    pub fn has_active_exec(&self) -> bool {
        self.active_exec.is_some()
    }

    pub fn send_control_frame(
        &mut self,
        deadline: Instant,
        msg: Msg,
    ) -> Result<u64, PushError> {
        let id = self.alloc_id();
        self.outbound.push(
            Priority::High,
            OutboundFrame {
                id,
                deadline: Some(deadline),
                msg,
            },
        )?;
        Ok(id)
    }

    fn alloc_id(&mut self) -> u64 {
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id < 2 {
                self.next_id = 2;
            }
            let in_use = self.routes.contains_key(&id)
                || self.active_exec.as_ref().is_some_and(|e| e.agent_id == id);
            if !in_use {
                return id;
            }
        }
    }

    /// Enqueue a legacy `Exec` request, preserving serialized order and per-exec timeout.
    pub fn enqueue_exec(&mut self, dest: Destination, request: WardenExec, admitted_at: Instant) {
        let span = Duration::from_millis(request.timeout_ms).saturating_add(RESULT_MARGIN);
        let deadline = super::bounded_deadline(admitted_at, span);
        self.exec_queue
            .push_back((PendingExec { dest, deadline }, request));
    }

    /// Forward a guest-owned control command concurrently on the appropriate priority lane.
    pub fn forward(&mut self, dest: Destination, cmd: GuestCommand, answers: &Answers<'_, '_>) {
        let (priority, kind, msg) = match cmd {
            GuestCommand::NotifyMaintenance(notice) => (
                Priority::High,
                RouteKind::Single,
                Msg::NotifyMaintenance(notice),
            ),
            GuestCommand::ExecStart(req) => {
                let kind = if req.stream {
                    RouteKind::ExecStartStreaming
                } else {
                    RouteKind::Single
                };
                (Priority::Normal, kind, Msg::ExecStart(req))
            }
            GuestCommand::ExecPoll { exec_id } => (
                Priority::Normal,
                RouteKind::Single,
                Msg::ExecPoll { exec_id },
            ),
            GuestCommand::ExecOutput {
                exec_id,
                stdout_offset,
                stderr_offset,
                max_bytes,
            } => (
                Priority::Normal,
                RouteKind::Single,
                Msg::ExecOutput {
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                    max_bytes,
                },
            ),
            GuestCommand::ExecKill { exec_id, signo } => (
                Priority::High,
                RouteKind::Single,
                Msg::ExecKill { exec_id, signo },
            ),
            GuestCommand::ExecSubscribe {
                exec_id,
                stdout_offset,
                stderr_offset,
            } => (
                Priority::Normal,
                RouteKind::ExecStream,
                Msg::ExecSubscribe {
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                },
            ),
            GuestCommand::FsRequest(req) => {
                let kind = match &req {
                    WardenFsRequest::Read { .. } => RouteKind::FsRead,
                    WardenFsRequest::WatchOpen { .. } => RouteKind::FsWatchOpen,
                    WardenFsRequest::Stat { .. }
                    | WardenFsRequest::Ls { .. }
                    | WardenFsRequest::Mkdir { .. }
                    | WardenFsRequest::Rm { .. }
                    | WardenFsRequest::Mv { .. }
                    | WardenFsRequest::WriteOpen { .. } => RouteKind::Single,
                };
                (Priority::Normal, kind, Msg::FsRequest(req))
            }
            GuestCommand::FsWriteChunk {
                stream_id,
                data,
                finish,
            } => {
                if self.is_write_stream_aborted(stream_id) {
                    if finish {
                        self.remove_aborted_write_stream(stream_id);
                    }
                    answers.reply_error(
                        dest,
                        ERRNO_EAGAIN,
                        "write stream aborted after outbound queue overflow",
                    );
                    return;
                }
                let kind = if finish {
                    RouteKind::FsWriteFinish { stream_id }
                } else {
                    RouteKind::FsWriteChunkNonFinal { stream_id }
                };
                (
                    Priority::Normal,
                    kind,
                    Msg::FsWriteChunk {
                        stream_id,
                        data,
                        finish,
                    },
                )
            }
            GuestCommand::FsWriteAbort { stream_id } => {
                if self.remove_aborted_write_stream(stream_id) {
                    answers.send_msg(dest, Msg::FsResponse(WardenFsResponse::Ok));
                    return;
                }
                (
                    Priority::High,
                    RouteKind::FsWriteAbort { stream_id },
                    Msg::FsWriteAbort { stream_id },
                )
            }
            GuestCommand::FsWatchClose { watch_id } => (
                Priority::High,
                RouteKind::FsWatchClose { watch_id },
                Msg::FsWatchClose { watch_id },
            ),
        };

        let id = self.alloc_id();
        let frame = OutboundFrame {
            id,
            deadline: None,
            msg,
        };
        if let Err(err) = self.outbound.push(priority, frame) {
            if let RouteKind::FsWriteChunkNonFinal { stream_id }
            | RouteKind::FsWriteFinish { stream_id } = kind
            {
                self.poison_write_stream(stream_id, err == PushError::Full);
            }
            let (code, message) = match err {
                PushError::Full => (ERRNO_EAGAIN, "guest agent outbound queue full"),
                PushError::Closed => (ERRNO_EIO, "guest agent writer unavailable"),
            };
            answers.reply_error(dest, code, message);
            return;
        }
        self.routes.insert(id, Route { dest, kind });
        if let RouteKind::FsWriteChunkNonFinal { stream_id } = kind {
            let tracked = self.write_stream_chunks.entry(stream_id).or_default();
            tracked.push_back(id);
            while tracked.len() > MAX_TRACKED_WRITE_CHUNKS_PER_STREAM {
                if let Some(evicted) = tracked.pop_front() {
                    self.routes.remove(&evicted);
                }
            }
        }
    }

    /// Route one decoded frame received from `rvisor-vivid-agent`.
    pub fn handle_agent_frame(
        &mut self,
        agent_id: u64,
        msg: Msg,
        received: Instant,
        answers: &Answers<'_, '_>,
    ) {
        if let Msg::FsWatchEvent(ev) = msg {
            if let Some(&client_id) = self.watches.get(&ev.watch_id) {
                answers.send_msg(
                    Destination {
                        client_id,
                        correlation_id: 0,
                    },
                    Msg::FsWatchEvent(ev),
                );
            }
            return;
        }

        if let Some(active) = self.active_exec
            && active.agent_id == agent_id
        {
            let result = match msg {
                Msg::ExecResult(result) => result,
                Msg::Error { code, message } => WardenExecResult::Failed { code, message },
                _ => return,
            };
            self.active_exec = None;
            if received < active.pending.deadline {
                answers.exec(active.pending.dest, result);
            }
            return;
        }

        let Some(route) = self.routes.get(&agent_id).copied() else {
            return;
        };

        match route.kind {
            RouteKind::Single => {
                self.routes.remove(&agent_id);
                answers.send_msg(route.dest, msg);
            }
            RouteKind::ExecStartStreaming => {
                if matches!(msg, Msg::ExecStarted { .. }) {
                    if let Some(entry) = self.routes.get_mut(&agent_id) {
                        entry.kind = RouteKind::ExecStream;
                    }
                } else {
                    self.routes.remove(&agent_id);
                }
                answers.send_msg(route.dest, msg);
            }
            RouteKind::ExecStream => {
                let terminal = matches!(
                    &msg,
                    Msg::Error { .. } | Msg::ExecStreamEvent(WardenExecStreamEvent::Done { .. })
                );
                if terminal {
                    self.routes.remove(&agent_id);
                }
                answers.send_msg(route.dest, msg);
            }
            RouteKind::FsRead => {
                let terminal =
                    matches!(&msg, Msg::Error { .. } | Msg::FsDataChunk { eof: true, .. });
                if terminal {
                    self.routes.remove(&agent_id);
                }
                answers.send_msg(route.dest, msg);
            }
            RouteKind::FsWatchOpen => {
                self.routes.remove(&agent_id);
                if let Msg::FsResponse(WardenFsResponse::WatchOpened { watch_id }) = &msg {
                    self.watches.insert(*watch_id, route.dest.client_id);
                }
                answers.send_msg(route.dest, msg);
            }
            RouteKind::FsWriteChunkNonFinal { stream_id } => {
                self.routes.remove(&agent_id);
                self.clear_write_stream(stream_id);
                answers.send_msg(route.dest, msg);
            }
            RouteKind::FsWriteFinish { stream_id } | RouteKind::FsWriteAbort { stream_id } => {
                self.routes.remove(&agent_id);
                self.clear_write_stream(stream_id);
                answers.send_msg(route.dest, msg);
            }
            RouteKind::FsWatchClose { watch_id } => {
                self.routes.remove(&agent_id);
                if matches!(&msg, Msg::FsResponse(WardenFsResponse::Ok))
                    || self.watches.get(&watch_id) == Some(&route.dest.client_id)
                {
                    self.watches.remove(&watch_id);
                }
                answers.send_msg(route.dest, msg);
            }
        }
    }

    /// Expire timed-out legacy `Exec` requests and dispatch the next queued `Exec` if idle.
    pub fn tick_execs(&mut self, now: Instant, answers: &Answers<'_, '_>) {
        if let Some(active) = self.active_exec
            && now >= active.pending.deadline
        {
            self.active_exec = None;
            active.pending.timed_out(answers);
        }
        // The caller's clock runs while another exec has the port. Never launch a command
        // that already timed out in the queue.
        self.exec_queue.retain(|(pending, _)| {
            if now < pending.deadline {
                true
            } else {
                pending.timed_out(answers);
                false
            }
        });
        if self.active_exec.is_none()
            && let Some((pending, request)) = self.exec_queue.pop_front()
        {
            let agent_id = self.alloc_id();
            let frame = OutboundFrame {
                id: agent_id,
                deadline: Some(pending.deadline),
                msg: Msg::Exec(request),
            };
            if self.outbound.push(Priority::Normal, frame).is_err() {
                answers.fail_exec(pending.dest, "guest agent writer unavailable");
            } else {
                self.active_exec = Some(ActiveExec { agent_id, pending });
            }
        }
    }

    /// Tear down streaming routes and active watches for a disconnected control client.
    pub fn on_client_disconnected(&mut self, client_id: u64) {
        let closed_watches: Vec<u64> = self
            .watches
            .iter()
            .filter_map(|(&watch_id, &owner)| (owner == client_id).then_some(watch_id))
            .collect();
        for watch_id in closed_watches {
            self.watches.remove(&watch_id);
            let id = self.alloc_id();
            let _ = self.outbound.push(
                Priority::High,
                OutboundFrame {
                    id,
                    deadline: None,
                    msg: Msg::FsWatchClose { watch_id },
                },
            );
        }

        let mut cleaned_streams = Vec::new();
        self.routes.retain(|_, route| {
            if route.dest.client_id != client_id {
                return true;
            }
            match route.kind {
                RouteKind::ExecStream | RouteKind::FsRead => false,
                RouteKind::FsWriteChunkNonFinal { stream_id } => {
                    cleaned_streams.push(stream_id);
                    false
                }
                RouteKind::Single
                | RouteKind::ExecStartStreaming
                | RouteKind::FsWatchOpen
                | RouteKind::FsWriteFinish { .. }
                | RouteKind::FsWriteAbort { .. }
                | RouteKind::FsWatchClose { .. } => true,
            }
        });
        for stream_id in cleaned_streams {
            self.write_stream_chunks.remove(&stream_id);
        }
    }

    /// Fail every pending request/stream route cleanly on agent disconnect or machine exit.
    pub fn fail_all(self, answers: &Answers<'_, '_>, reason: &str) {
        if let Some(active) = self.active_exec {
            answers.fail_exec(active.pending.dest, reason);
        }
        for (pending, _) in self.exec_queue {
            answers.fail_exec(pending.dest, reason);
        }
        for (_, route) in self.routes {
            if !matches!(route.kind, RouteKind::FsWriteChunkNonFinal { .. }) {
                answers.reply_error(route.dest, ERRNO_EIO, reason);
            }
        }
    }

    fn clear_write_stream(&mut self, stream_id: u64) {
        if let Some(chunk_ids) = self.write_stream_chunks.remove(&stream_id) {
            for id in chunk_ids {
                self.routes.remove(&id);
            }
        }
    }

    fn is_write_stream_aborted(&self, stream_id: u64) -> bool {
        self.aborted_write_streams.contains(&stream_id)
    }

    fn remove_aborted_write_stream(&mut self, stream_id: u64) -> bool {
        if let Some(pos) = self
            .aborted_write_streams
            .iter()
            .position(|&id| id == stream_id)
        {
            self.aborted_write_streams.remove(pos);
            true
        } else {
            false
        }
    }

    fn poison_write_stream(&mut self, stream_id: u64, send_abort: bool) {
        self.clear_write_stream(stream_id);
        if !self.is_write_stream_aborted(stream_id) {
            if self.aborted_write_streams.len() >= MAX_ABORTED_WRITE_STREAMS {
                self.aborted_write_streams.pop_front();
            }
            self.aborted_write_streams.push_back(stream_id);
        }
        if send_abort {
            let id = self.alloc_id();
            let _ = self.outbound.push(
                Priority::High,
                OutboundFrame {
                    id,
                    deadline: None,
                    msg: Msg::FsWriteAbort { stream_id },
                },
            );
        }
    }

    #[cfg(test)]
    pub(super) fn active_route_count(&self) -> usize {
        self.routes.len()
    }

    #[cfg(test)]
    pub(super) fn tracked_write_chunk_count(&self, stream_id: u64) -> usize {
        self.write_stream_chunks
            .get(&stream_id)
            .map_or(0, VecDeque::len)
    }
}

#[cfg(test)]
#[path = "mux_test.rs"]
mod tests;
