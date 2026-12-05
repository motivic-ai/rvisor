//! `GET /v1/sandboxes/<id>/attach` and `/output`: a job's console, held by its worker.
//!
//! The API checks the caller owns the job, dials the hosting worker on its `--listen`
//! socket with a fenced console request, and after a `101` copies bytes between the
//! client and the worker without reading the `rvisor-console/1` frames.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::console::CONSOLE_UPGRADE_PROTOCOL;
use rvisor_protocol::peer_auth::PEER_AUTH_LEN;
use rvisor_protocol::{
    ConsoleAttachRequest, ConsoleReadRequest, ConsoleStatus, ExitRecord, JobId, LeaderTerm,
    LeaseTerm, PlacementEpoch, PlacementRecord,
};

use crate::http::{HttpRequest, HttpResponse};
use crate::idle_pause::ActivityGuard;
use crate::routes::{
    ApiState, DEFAULT_TERMINATE_GRACE_MS, TerminateWait, WorkerLookupError,
    backend_unavailable_response, execute_terminate_at_epoch, parse_job_id, resolve_worker,
    wait_for_placement_for_terminate,
};
use crate::tenancy::AuthIdentity;
use crate::worker_rpc::{WorkerRpcError, WorkerStream, open_console, read_console};

const OUTPUT_MAX_LEN: u32 = 1 << 20;
const RELAY_POLL: Duration = Duration::from_millis(200);
const MTLS_RELAY_IDLE_SLEEP: Duration = Duration::from_millis(2);
const EXIT_LINGER: Duration = Duration::from_secs(5);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const RELAY_CHUNK: usize = 64 * 1024;

/// Concurrent attach streams, capped below the connection limit so attaches cannot
/// take every HTTP connection slot.
#[derive(Debug)]
pub(crate) struct AttachSlots {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl AttachSlots {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            used: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    fn take(&self) -> Option<AttachSlot> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()?;
        Some(AttachSlot(Arc::clone(&self.used)))
    }
}

#[derive(Debug)]
struct AttachSlot(Arc<AtomicUsize>);

impl Drop for AttachSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// An accepted attach: the worker connection and what to do when the stream ends.
#[derive(Debug)]
pub(crate) struct ConsoleUpgrade {
    worker: WorkerStream,
    job_id: JobId,
    attach_epoch: PlacementEpoch,
    kill_on_close: bool,
    auth: AuthIdentity,
    _slot: AttachSlot,
    _activity: ActivityGuard,
}

pub(crate) struct Target {
    pub(crate) listen_addr: String,
    pub(crate) leader_term: LeaderTerm,
    pub(crate) lease_term: LeaseTerm,
    pub(crate) epoch: PlacementEpoch,
}

fn error(
    wants_json: bool,
    status: u16,
    reason: &'static str,
    code: &str,
    msg: &str,
) -> HttpResponse {
    HttpResponse::error(wants_json, status, reason, code, msg)
}

fn not_found(job_id: JobId, wants_json: bool) -> HttpResponse {
    error(
        wants_json,
        404,
        "Not Found",
        "not_found",
        &format!("sandbox {} not found", job_id),
    )
}

fn not_placed(wants_json: bool) -> HttpResponse {
    error(
        wants_json,
        409,
        "Conflict",
        "job_not_placed",
        "sandbox has not been placed on a worker yet",
    )
}

fn placement_from_exit(exit: ExitRecord) -> Option<PlacementRecord> {
    if exit.worker_id == 0 || exit.epoch.0 == 0 {
        return None;
    }
    Some(PlacementRecord::assigned(
        exit.job_id,
        exit.worker_id,
        exit.attempt,
        exit.epoch,
        0,
        0,
        0,
    ))
}

/// Find the worker that holds `job_id`'s console, after the same ownership check as
/// `GET /v1/sandboxes/<id>`.
fn locate(
    job_id: JobId,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> Result<Target, HttpResponse> {
    locate_worker(job_id, auth, state, wants_json, WorkerOperation::Console)
}

pub(crate) enum WorkerOperation {
    Console,
    Exec { snapshot: bool },
    ExecHandle,
    Fs,
}

pub(crate) fn locate_worker(
    job_id: JobId,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
    operation: WorkerOperation,
) -> Result<Target, HttpResponse> {
    let status = state
        .backend
        .query_job(job_id)
        .map_err(|err| backend_unavailable_response(&err, wants_json))?;
    if !status.found {
        return Err(not_found(job_id, wants_json));
    }
    if let AuthIdentity::Tenant(tid) = auth
        && status.create_request.is_none_or(|r| r.tenant_id != tid)
    {
        return Err(not_found(job_id, wants_json));
    }
    if matches!(operation, WorkerOperation::Exec { snapshot: true })
        && status
            .create_request
            .is_some_and(|r| r.runtime == rvisor_protocol::JobRuntime::Vivid)
    {
        return Err(HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_request",
            "exec with snapshot is not supported on a `vivid` sandbox",
        ));
    }
    if matches!(operation, WorkerOperation::ExecHandle | WorkerOperation::Fs)
        && status
            .create_request
            .is_some_and(|r| r.runtime == rvisor_protocol::JobRuntime::Bare)
    {
        let msg = if matches!(operation, WorkerOperation::Fs) {
            "filesystem operations require a sandbox"
        } else {
            "exec requires a sandbox, not a bare job"
        };
        return Err(HttpResponse::error(
            wants_json,
            400,
            "Bad Request",
            "invalid_request",
            msg,
        ));
    }
    let placement = if matches!(
        operation,
        WorkerOperation::Exec { .. } | WorkerOperation::ExecHandle | WorkerOperation::Fs
    ) {
        if status.exit.is_some() {
            return Err(error(
                wants_json,
                409,
                "Conflict",
                "sandbox_exited",
                "sandbox has exited",
            ));
        }
        if status.ready {
            status.placement
        } else {
            let ready = state
                .backend
                .wait_ready(job_id, state.default_wait_timeout_ms, &state.stop)
                .map_err(|err| backend_unavailable_response(&err, wants_json))?;
            if !ready.ready {
                return Err(error(
                    wants_json,
                    409,
                    "Conflict",
                    "sandbox_not_ready",
                    if ready.failed_message.is_empty() {
                        "sandbox did not become ready"
                    } else {
                        &ready.failed_message
                    },
                ));
            }
            ready.placement
        }
    } else {
        status.placement
    };
    let placement = match placement {
        Some(p) => p,
        None => match status.exit {
            Some(exit) => match placement_from_exit(exit) {
                Some(p) => p,
                None => return Err(not_placed(wants_json)),
            },
            None => match wait_for_placement_for_terminate(job_id, state, None)
                .map_err(|err| backend_unavailable_response(&err, wants_json))?
            {
                TerminateWait::Placed(p, _) => p,
                TerminateWait::AlreadyExited(exit) => match exit.and_then(placement_from_exit) {
                    Some(p) => p,
                    None => return Err(not_placed(wants_json)),
                },
                TerminateWait::NotFound => return Err(not_found(job_id, wants_json)),
                TerminateWait::TimedOut | TerminateWait::DeadlineExceeded => {
                    return Err(not_placed(wants_json));
                }
            },
        },
    };
    let (_, leader_term, _) = state
        .backend
        .ping_shard(job_id.shard)
        .map_err(|err| backend_unavailable_response(&err, wants_json))?;
    let worker = resolve_worker(job_id, &placement, state).map_err(|err| match err {
        WorkerLookupError::Backend(err) => backend_unavailable_response(&err, wants_json),
        WorkerLookupError::NotFound(msg) => error(
            wants_json,
            503,
            "Service Unavailable",
            "worker_not_found",
            &msg,
        ),
    })?;
    Ok(Target {
        listen_addr: worker.listen_addr,
        leader_term,
        lease_term: worker.lease_term,
        epoch: placement.epoch,
    })
}

fn status_error(status: ConsoleStatus, wants_json: bool) -> Option<HttpResponse> {
    match status {
        ConsoleStatus::Ok => None,
        ConsoleStatus::NotFound => Some(error(
            wants_json,
            409,
            "Conflict",
            "worker_job_not_found",
            "hosting worker reported sandbox not found",
        )),
        ConsoleStatus::NoConsole => Some(error(
            wants_json,
            409,
            "Conflict",
            "no_console",
            "the hosting worker has no console for this sandbox: it restarted since the \
             sandbox started, or it has dropped the output",
        )),
        ConsoleStatus::Busy => Some(error(
            wants_json,
            503,
            "Service Unavailable",
            "console_busy",
            "the hosting worker has too many console streams open",
        )),
    }
}

fn rpc_error(err: &WorkerRpcError, wants_json: bool) -> HttpResponse {
    match err {
        WorkerRpcError::NoReply => error(
            wants_json,
            501,
            "Not Implemented",
            "not_implemented",
            "the hosting worker, or its control plane, predates the console protocol",
        ),
        WorkerRpcError::Refused => error(
            wants_json,
            503,
            "Service Unavailable",
            "worker_unavailable",
            "the hosting worker refused the connection (busy or restarting); retry",
        ),
        other => error(
            wants_json,
            502,
            "Bad Gateway",
            "worker_unreachable",
            &other.to_string(),
        ),
    }
}

fn parse_offset(req: &HttpRequest) -> Result<u64, String> {
    match req.query_param("offset") {
        None => Ok(0),
        Some(v) => v
            .parse()
            .map_err(|_| format!("invalid offset `{v}`: expected an unsigned integer")),
    }
}

fn has_token(req: &HttpRequest, header: &str, token: &str) -> bool {
    req.headers_named(header)
        .flat_map(|v| v.split(','))
        .any(|t| t.trim_matches([' ', '\t']).eq_ignore_ascii_case(token))
}

pub(crate) fn handle_output(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => return error(wants_json, 400, "Bad Request", "invalid_job_id", &msg),
    };
    let offset = match parse_offset(req) {
        Ok(o) => o,
        Err(msg) => return error(wants_json, 400, "Bad Request", "invalid_request", &msg),
    };
    let target = match locate(job_id, auth, state, wants_json) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let _activity = state
        .idle_tracker
        .begin_activity(job_id, state.now_unix_ms());
    let read = ConsoleReadRequest {
        leader_term: target.leader_term,
        lease_term: target.lease_term,
        job_id,
        epoch: target.epoch,
        offset,
        max_len: OUTPUT_MAX_LEN,
        auth: [0; PEER_AUTH_LEN],
    };
    match read_console(
        &target.listen_addr,
        read,
        state.worker_rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    ) {
        Ok(resp) => {
            if let Some(err) = status_error(resp.status, wants_json) {
                return err;
            }
            let next = resp.offset + resp.data.len() as u64;
            HttpResponse::bytes(200, "OK", "application/octet-stream", resp.data)
                .with_header("X-Rvisor-Output-Offset", resp.offset.to_string())
                .with_header("X-Rvisor-Output-Next", next.to_string())
        }
        Err(err) => rpc_error(&err, wants_json),
    }
}

pub(crate) fn console_upgrade_requested(req: &HttpRequest) -> bool {
    has_token(req, "upgrade", CONSOLE_UPGRADE_PROTOCOL) && has_token(req, "connection", "upgrade")
}

pub(crate) fn attach_options(
    req: &HttpRequest,
    wants_json: bool,
) -> Result<(u64, bool), HttpResponse> {
    if !console_upgrade_requested(req) {
        return Err(error(
            wants_json,
            400,
            "Bad Request",
            "upgrade_required",
            "attach needs `Connection: Upgrade` and `Upgrade: rvisor-console/1`",
        )
        .with_header("Upgrade", CONSOLE_UPGRADE_PROTOCOL));
    }
    let offset = match parse_offset(req) {
        Ok(o) => o,
        Err(msg) => {
            return Err(error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                &msg,
            ));
        }
    };
    let kill_on_close = match crate::http::parse_bool_query_param(req, "kill_on_close") {
        Ok(val) => val.unwrap_or(false),
        Err(msg) => {
            return Err(error(
                wants_json,
                400,
                "Bad Request",
                "invalid_request",
                &msg,
            ));
        }
    };
    Ok((offset, kill_on_close))
}

pub(crate) fn handle_attach(
    id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    wants_json: bool,
) -> HttpResponse {
    let (offset, kill_on_close) = match attach_options(req, wants_json) {
        Ok(options) => options,
        Err(error) => return error,
    };
    let job_id = match parse_job_id(id_str) {
        Ok(id) => id,
        Err(msg) => return error(wants_json, 400, "Bad Request", "invalid_job_id", &msg),
    };
    let target = match locate(job_id, auth, state, wants_json) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let Some(slot) = state.attaches.take() else {
        return error(
            wants_json,
            503,
            "Service Unavailable",
            "too_many_attaches",
            "too many console streams are open on this API server",
        );
    };
    let activity = state
        .idle_tracker
        .begin_activity(job_id, state.now_unix_ms());
    let attach = ConsoleAttachRequest {
        leader_term: target.leader_term,
        lease_term: target.lease_term,
        job_id,
        epoch: target.epoch,
        offset,
        auth: [0; PEER_AUTH_LEN],
    };
    match open_console(
        &target.listen_addr,
        attach,
        state.worker_rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
    ) {
        Ok((status, worker)) => {
            if let Some(err) = status_error(status, wants_json) {
                return err;
            }
            HttpResponse::switching_protocols(
                CONSOLE_UPGRADE_PROTOCOL,
                ConsoleUpgrade {
                    worker,
                    job_id,
                    attach_epoch: target.epoch,
                    kill_on_close,
                    auth,
                    _slot: slot,
                    _activity: activity,
                },
            )
        }
        Err(err) => rpc_error(&err, wants_json),
    }
}

fn keepalive(stream: &TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&ka);
}

fn timed_out(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Write all of `buf`, waiting out a peer that is slow to read until `give_up`.
fn write_all_until(mut w: &TcpStream, mut buf: &[u8], give_up: &dyn Fn() -> bool) -> bool {
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => return false,
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if timed_out(&e) => {
                if give_up() {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Copy bytes between an upgraded client connection and the worker until either side
/// ends or the server stops; then apply `kill_on_close`.
pub(crate) fn relay(
    up: ConsoleUpgrade,
    mut client: TcpStream,
    buffered: Vec<u8>,
    state: &ApiState,
) {
    let ConsoleUpgrade {
        worker,
        job_id,
        attach_epoch,
        kill_on_close,
        auth,
        _slot,
        _activity,
    } = up;
    match worker {
        WorkerStream::Plain(worker_tcp) => {
            copy_both_ways_plain(&client, &worker_tcp, &buffered, &state.stop);
            let _ = worker_tcp.shutdown(Shutdown::Both);
        }
        WorkerStream::Mtls(mut worker_tls) => {
            copy_both_ways_mtls(&mut client, &mut worker_tls, &buffered, &state.stop);
            let _ = worker_tls.get_ref().shutdown(Shutdown::Both);
        }
    }
    let _ = client.shutdown(Shutdown::Both);
    if kill_on_close
        && let Err(err) = execute_terminate_at_epoch(
            job_id,
            DEFAULT_TERMINATE_GRACE_MS,
            auth,
            state,
            None,
            attach_epoch,
        )
    {
        eprintln!(
            "rvisor-infra-api: kill_on_close terminate failed for sandbox {job_id} (epoch {}): {err:?}",
            attach_epoch.0
        );
    }
}

fn copy_both_ways_mtls(
    client: &mut TcpStream,
    worker: &mut rvisor_infra_svid::MtlsClientStream,
    buffered: &[u8],
    stop: &Arc<AtomicBool>,
) {
    keepalive(client);
    keepalive(worker.get_ref());
    let _ = client.set_nodelay(true);
    let _ = worker.get_ref().set_nodelay(true);
    if client.set_nonblocking(true).is_err() || worker.get_ref().set_nonblocking(true).is_err() {
        return;
    }

    let mut to_worker: Vec<u8> = buffered.to_vec();
    let mut to_worker_off = 0usize;
    let mut to_client: Vec<u8> = Vec::new();
    let mut to_client_off = 0usize;
    let mut buf = vec![0u8; RELAY_CHUNK];
    let mut worker_eof = false;
    let mut client_write_closed = false;
    let mut linger_until: Option<Instant> = None;

    loop {
        if stop.load(Ordering::Acquire) || linger_until.is_some_and(|t| Instant::now() >= t) {
            break;
        }
        let mut progressed = false;

        // 1. Flush queued client -> worker bytes.
        if !worker_eof && to_worker_off < to_worker.len() {
            match worker.write(&to_worker[to_worker_off..]) {
                Ok(0) => {
                    worker_eof = true;
                    progressed = true;
                }
                Ok(n) => {
                    to_worker_off += n;
                    progressed = true;
                    if to_worker_off == to_worker.len() {
                        to_worker.clear();
                        to_worker_off = 0;
                    }
                    let _ = worker.flush();
                }
                Err(e) if e.kind() == ErrorKind::Interrupted || timed_out(&e) => {
                    let _ = worker.flush();
                }
                Err(_) => {
                    worker_eof = true;
                    progressed = true;
                }
            }
        }

        // 2. Flush queued worker -> client bytes.
        if to_client_off < to_client.len() {
            match client.write(&to_client[to_client_off..]) {
                Ok(0) => break,
                Ok(n) => {
                    to_client_off += n;
                    progressed = true;
                    if to_client_off == to_client.len() {
                        to_client.clear();
                        to_client_off = 0;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted || timed_out(&e) => {}
                Err(_) => break,
            }
        }

        // 3. Once worker has reached EOF and all buffered worker output has drained to the
        //    client, half-close the client write side and start the exit linger timer.
        if worker_eof && to_client_off == to_client.len() && !client_write_closed {
            let _ = client.shutdown(Shutdown::Write);
            client_write_closed = true;
            if linger_until.is_none() {
                linger_until = Some(Instant::now() + EXIT_LINGER);
            }
        }

        // 4. Read worker -> client when outbound client buffer is empty.
        if !worker_eof && to_client.is_empty() {
            match worker.read(&mut buf) {
                Ok(0) => {
                    worker_eof = true;
                    progressed = true;
                }
                Ok(n) => {
                    to_client.extend_from_slice(&buf[..n]);
                    progressed = true;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted || timed_out(&e) => {}
                Err(_) => {
                    worker_eof = true;
                    progressed = true;
                }
            }
        }

        // 5. Read client -> worker when outbound worker buffer is empty.
        if to_worker.is_empty() {
            match client.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if linger_until.is_none() && !worker_eof {
                        to_worker.extend_from_slice(&buf[..n]);
                        progressed = true;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted || timed_out(&e) => {}
                Err(_) => break,
            }
        }

        if !progressed {
            let _ = worker.flush();
            if client.take_error().is_ok_and(|e| e.is_some()) {
                break;
            }
            thread::sleep(MTLS_RELAY_IDLE_SLEEP);
        }
    }
}

fn copy_both_ways_plain(
    client: &TcpStream,
    worker: &TcpStream,
    buffered: &[u8],
    stop: &Arc<AtomicBool>,
) {
    for s in [client, worker] {
        keepalive(s);
        let _ = s.set_nodelay(true);
        if s.set_read_timeout(Some(RELAY_POLL)).is_err()
            || s.set_write_timeout(Some(RELAY_POLL)).is_err()
        {
            return;
        }
    }
    let (Ok(client_w), Ok(worker_r)) = (client.try_clone(), worker.try_clone()) else {
        return;
    };
    let client_gone = Arc::new(AtomicBool::new(false));
    let worker_done = Arc::new(AtomicBool::new(false));

    let down = {
        let stop = Arc::clone(stop);
        let client_gone = Arc::clone(&client_gone);
        let worker_done = Arc::clone(&worker_done);
        thread::Builder::new()
            .name("rvisor-api-console".into())
            .spawn(move || {
                let give_up =
                    || stop.load(Ordering::Acquire) || client_gone.load(Ordering::Acquire);
                let mut buf = vec![0u8; RELAY_CHUNK];
                let mut r = &worker_r;
                loop {
                    match r.read(&mut buf) {
                        Ok(0) => {
                            let _ = client_w.shutdown(Shutdown::Write);
                            break;
                        }
                        Ok(n) => {
                            if !write_all_until(&client_w, &buf[..n], &give_up) {
                                break;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(e) if timed_out(&e) => {
                            if give_up() || client_w.take_error().is_ok_and(|e| e.is_some()) {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                worker_done.store(true, Ordering::Release);
            })
    };
    let Ok(down) = down else {
        return;
    };

    let worker_alive = || !stop.load(Ordering::Acquire) && !worker_done.load(Ordering::Acquire);
    if write_all_until(worker, buffered, &|| !worker_alive()) {
        let mut buf = vec![0u8; RELAY_CHUNK];
        let mut r = client;
        let mut linger_until: Option<Instant> = None;
        loop {
            if linger_until.is_none() && worker_done.load(Ordering::Acquire) {
                linger_until = Some(Instant::now() + EXIT_LINGER);
            }
            if stop.load(Ordering::Acquire) || linger_until.is_some_and(|t| Instant::now() >= t) {
                break;
            }
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if linger_until.is_none() {
                        let _ = write_all_until(worker, &buf[..n], &|| !worker_alive());
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted || timed_out(&e) => {}
                Err(_) => break,
            }
        }
    }
    client_gone.store(true, Ordering::Release);
    let _ = worker.shutdown(Shutdown::Both);
    let _ = down.join();
}

#[cfg(test)]
#[path = "console_test.rs"]
mod tests;
