//! Per-session `RVDR` shared-memory RPC loop and request dispatch.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_ring::{RingEndpoint, RingError};

use crate::error::{StatusCode, WorkerDataError};
use crate::proto::{
    RVDR_HEADER_LEN, RequestView, WORKER_DATA_PROTO_VERSION, decode_request_view,
    encode_error_into, encode_hello_ack_into, encode_pong_into, encode_queue_acked_into,
    encode_queue_deliveries_into, encode_queue_nacked_into, encode_queue_opened_into,
    encode_queue_put_ack_into, encode_ring_appended_into, encode_ring_lagged_into,
    encode_ring_opened_into, encode_ring_seeked_into, encode_upstream_reply_into,
    negotiate_version, truncate_utf8,
};
use crate::shm_queue::MAX_VISIBILITY_TIMEOUT_MS;

use super::catalog::DaemonShared;
use super::handle::SessionPermit;

fn encode_error_fitting_frame(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    code: StatusCode,
    message: &str,
    max_frame_bytes: usize,
) -> Result<(), WorkerDataError> {
    let max_msg_bytes = max_frame_bytes.saturating_sub(RVDR_HEADER_LEN + 6);
    let capped = truncate_utf8(message, max_msg_bytes);
    encode_error_into(out, version, req_id, code, capped)
}

pub(super) fn serve_session(
    shared: Arc<DaemonShared>,
    mut endpoint: RingEndpoint,
    _permit: SessionPermit,
) {
    shared.accepted_sessions.fetch_add(1, Ordering::Relaxed);

    let poll_interval = shared
        .config
        .session_poll_interval
        .max(Duration::from_millis(1));
    let max_frame_bytes = endpoint.tx().max_msg_len() as usize;

    // Reusable per-session scratch buffers (zero allocation per RPC on the hot path!).
    let mut rx_buf = Vec::with_capacity(max_frame_bytes.min(64 * 1024));
    let mut tx_buf = Vec::with_capacity(max_frame_bytes.min(64 * 1024));
    let mut delivery_id_scratch = Vec::<u64>::with_capacity(64);

    // Phase 1: Version-negotiating `Hello` handshake (bounded by `hello_timeout`).
    let hello_deadline = Instant::now().checked_add(shared.config.hello_timeout);
    let (job_id, negotiated_version) = loop {
        if shared.shutdown.load(Ordering::Acquire) {
            endpoint.close();
            return;
        }
        let step = match hello_deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    endpoint.close();
                    return;
                }
                dl.duration_since(now).min(poll_interval)
            }
            None => poll_interval,
        };
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(step)) {
            Ok(_) => {}
            Err(RingError::TimedOut) => continue,
            Err(_) => {
                endpoint.close();
                return;
            }
        }

        let frame = match decode_request_view(&rx_buf) {
            Ok(f) => f,
            Err(err) => {
                let (code, msg) = err.to_wire();
                if encode_error_fitting_frame(
                    &mut tx_buf,
                    WORKER_DATA_PROTO_VERSION,
                    0,
                    code,
                    &msg,
                    max_frame_bytes,
                )
                .is_ok()
                {
                    let _ = send_with_shutdown(
                        &mut endpoint,
                        &tx_buf,
                        &shared.shutdown,
                        poll_interval,
                        Duration::from_secs(5),
                    );
                }
                endpoint.close();
                return;
            }
        };

        let RequestView::Hello {
            min_version,
            max_version,
            job_id,
        } = frame.request
        else {
            if encode_error_fitting_frame(
                &mut tx_buf,
                WORKER_DATA_PROTO_VERSION,
                frame.header.req_id,
                StatusCode::Protocol,
                "first RVDR request on session must be Hello",
                max_frame_bytes,
            )
            .is_ok()
            {
                let _ = send_with_shutdown(
                    &mut endpoint,
                    &tx_buf,
                    &shared.shutdown,
                    poll_interval,
                    Duration::from_secs(5),
                );
            }
            endpoint.close();
            return;
        };

        // decode_request_view has already refused a range without a common version.
        let Ok(negotiated) = negotiate_version(min_version, max_version) else {
            endpoint.close();
            return;
        };

        if encode_hello_ack_into(
            &mut tx_buf,
            negotiated,
            frame.header.req_id,
            negotiated,
            endpoint.tx().max_msg_len(),
        )
        .is_err()
            || send_with_shutdown(
                &mut endpoint,
                &tx_buf,
                &shared.shutdown,
                poll_interval,
                Duration::from_secs(5),
            )
            .is_err()
        {
            endpoint.close();
            return;
        }
        break (job_id, negotiated);
    };

    // Phase 2: Main shared-memory request/response loop.
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(poll_interval)) {
            Ok(_) => {}
            Err(RingError::TimedOut) => continue,
            Err(_) => break,
        }

        shared.requests_handled.fetch_add(1, Ordering::Relaxed);

        let frame = match decode_request_view(&rx_buf) {
            Ok(f) => f,
            Err(err) => {
                let (code, msg) = err.to_wire();
                if encode_error_fitting_frame(
                    &mut tx_buf,
                    negotiated_version,
                    0,
                    code,
                    &msg,
                    max_frame_bytes,
                )
                .is_ok()
                {
                    let _ = send_with_shutdown(
                        &mut endpoint,
                        &tx_buf,
                        &shared.shutdown,
                        poll_interval,
                        Duration::from_secs(5),
                    );
                }
                break;
            }
        };

        let req_id = frame.header.req_id;
        if frame.header.version != negotiated_version {
            let err = WorkerDataError::UnsupportedVersion {
                found: frame.header.version,
                min: negotiated_version,
                max: negotiated_version,
            };
            let (code, msg) = err.to_wire();
            if encode_error_fitting_frame(
                &mut tx_buf,
                negotiated_version,
                req_id,
                code,
                &msg,
                max_frame_bytes,
            )
            .is_ok()
            {
                let _ = send_with_shutdown(
                    &mut endpoint,
                    &tx_buf,
                    &shared.shutdown,
                    poll_interval,
                    Duration::from_secs(5),
                );
            }
            break;
        }

        let pure_read = match &frame.request {
            RequestView::Ping | RequestView::Hello { .. } => true,
            RequestView::UpstreamRelay { payload, .. } => payload.get(8..10).is_some_and(|op| {
                crate::upstream::is_pure_read_opcode(u16::from_le_bytes([op[0], op[1]]))
            }),
            _ => false,
        };
        let result = handle_request(
            &shared,
            job_id,
            negotiated_version,
            req_id,
            frame.request,
            max_frame_bytes,
            &mut tx_buf,
            &mut delivery_id_scratch,
        );

        let error = match result {
            Err(err) => Some(err),
            Ok(len) if len <= max_frame_bytes => None,
            Ok(len) if pure_read => Some(WorkerDataError::MessageTooLarge {
                len,
                max: max_frame_bytes,
            }),
            Ok(len) => Some(WorkerDataError::UpstreamOutcomeUnknown(format!(
                "executed request's {len}-byte reply exceeds frame limit {max_frame_bytes}"
            ))),
        };
        if let Some(err) = error {
            let (code, msg) = err.to_wire();
            if encode_error_fitting_frame(
                &mut tx_buf,
                negotiated_version,
                req_id,
                code,
                &msg,
                max_frame_bytes,
            )
            .is_err()
            {
                break;
            }
        }

        if send_with_shutdown(
            &mut endpoint,
            &tx_buf,
            &shared.shutdown,
            poll_interval,
            Duration::from_secs(10),
        )
        .is_err()
        {
            break;
        }
    }

    endpoint.close();
}

fn send_with_shutdown(
    endpoint: &mut RingEndpoint,
    msg: &[u8],
    shutdown: &AtomicBool,
    poll_interval: Duration,
    max_wait: Duration,
) -> Result<(), RingError> {
    // Attempt an immediate non-blocking send first so an already-completed in-flight request
    // delivers its reply cleanly even if `shutdown` was signaled concurrently.
    match endpoint.try_send(msg) {
        Ok(()) => return Ok(()),
        Err(RingError::Full) => {}
        Err(err) => return Err(err),
    }

    let deadline = Instant::now().checked_add(max_wait);
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Err(RingError::Closed);
        }
        let step = match deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    return Err(RingError::TimedOut);
                }
                dl.duration_since(now).min(poll_interval)
            }
            None => poll_interval,
        };
        match endpoint.send_blocking(msg, Some(step)) {
            Ok(()) => return Ok(()),
            Err(RingError::TimedOut) => continue,
            Err(err) => return Err(err),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_request(
    shared: &DaemonShared,
    job_id: JobId,
    version: u16,
    req_id: u64,
    req: RequestView<'_>,
    max_frame_bytes: usize,
    tx_buf: &mut Vec<u8>,
    delivery_id_scratch: &mut Vec<u64>,
) -> Result<usize, WorkerDataError> {
    match req {
        RequestView::Hello { .. } => Err(WorkerDataError::Protocol(
            "unexpected duplicate Hello request".into(),
        )),
        RequestView::Ping => encode_pong_into(tx_buf, version, req_id),
        RequestView::RingCreateOrOpen { name, capacity } => {
            let (ring_id, ring) = shared.create_or_open_ring(name, capacity)?;
            let info = ring.info();
            encode_ring_opened_into(
                tx_buf,
                version,
                req_id,
                ring_id,
                info.earliest_seq,
                info.tail_seq,
                info.capacity,
            )
        }
        RequestView::RingAppendBatch { ring_id, items } => {
            let ring = shared.get_ring(ring_id)?;
            for item in items {
                crate::shm_ring::check_append_size(item.len(), max_frame_bytes)?;
            }
            let (first_seq, last_seq, tail_seq) = ring.append_batch_slices(items);
            encode_ring_appended_into(tx_buf, version, req_id, first_seq, last_seq, tail_seq)
        }
        RequestView::RingFetch {
            ring_id,
            reader_id,
            from_seq,
            max_items,
            max_bytes,
        } => {
            let ring = shared.get_ring(ring_id)?;
            ring.fetch_from_into_rvdr_frame(
                tx_buf,
                version,
                req_id,
                job_id,
                reader_id,
                from_seq,
                max_items,
                max_bytes,
                max_frame_bytes,
            )
        }
        RequestView::RingSeek {
            ring_id,
            reader_id,
            target,
        } => {
            let ring = shared.get_ring(ring_id)?;
            match ring.seek_scoped(job_id, reader_id, target) {
                Ok((cursor, earliest_seq, tail_seq)) => {
                    encode_ring_seeked_into(tx_buf, version, req_id, cursor, earliest_seq, tail_seq)
                }
                Err(WorkerDataError::RingLagged {
                    requested_seq,
                    earliest_seq,
                    tail_seq,
                }) => encode_ring_lagged_into(
                    tx_buf,
                    version,
                    req_id,
                    requested_seq,
                    earliest_seq,
                    tail_seq,
                ),
                Err(other) => Err(other),
            }
        }
        RequestView::QueueCreateOrOpen {
            name,
            capacity,
            default_visibility_ms,
        } => {
            let (queue_id, queue) =
                shared.create_or_open_queue(name, capacity, default_visibility_ms)?;
            encode_queue_opened_into(tx_buf, version, req_id, queue_id, queue.depth() as u32)
        }
        RequestView::QueuePutBatch { queue_id, items } => {
            let queue = shared.get_queue(queue_id)?;
            let (first_seq, count, depth) = queue.put_batch_slices(items)?;
            encode_queue_put_ack_into(tx_buf, version, req_id, first_seq, count, depth)
        }
        RequestView::QueueGet {
            queue_id,
            consumer_id,
            max_items,
            visibility_timeout_ms,
        } => {
            if visibility_timeout_ms > MAX_VISIBILITY_TIMEOUT_MS {
                return Err(WorkerDataError::InvalidRequest(format!(
                    "visibility timeout {visibility_timeout_ms}ms exceeds maximum {MAX_VISIBILITY_TIMEOUT_MS}ms"
                )));
            }
            let queue = shared.get_queue(queue_id)?;
            let vis = if visibility_timeout_ms == 0 {
                None
            } else {
                Some(Duration::from_millis(visibility_timeout_ms))
            };
            let items = queue.get_capped_at(
                consumer_id,
                max_items as usize,
                max_frame_bytes.min(crate::upstream::MAX_RVDT_FRAME_LEN + RVDR_HEADER_LEN),
                vis,
                Instant::now(),
            )?;
            encode_queue_deliveries_into(tx_buf, version, req_id, &items)
        }
        RequestView::QueueAck {
            queue_id,
            delivery_ids_raw,
            count,
        } => {
            let queue = shared.get_queue(queue_id)?;
            decode_u64_slice_into(delivery_ids_raw, count, delivery_id_scratch);
            let acked = queue.ack_batch(delivery_id_scratch);
            encode_queue_acked_into(tx_buf, version, req_id, acked)
        }
        RequestView::QueueNack {
            queue_id,
            delivery_ids_raw,
            count,
        } => {
            let queue = shared.get_queue(queue_id)?;
            decode_u64_slice_into(delivery_ids_raw, count, delivery_id_scratch);
            let nacked = queue.nack_batch(delivery_id_scratch);
            encode_queue_nacked_into(tx_buf, version, req_id, nacked)
        }
        RequestView::UpstreamRelay { object_id, payload } => {
            let guard = shared.upstream.read().unwrap_or_else(|e| e.into_inner());
            let relay = guard.as_ref().ok_or_else(|| {
                WorkerDataError::UpstreamUnavailable(
                    "no upstream data relay backend is configured".into(),
                )
            })?;
            let reply = relay.forward(job_id, object_id, payload)?;
            let len = RVDR_HEADER_LEN + 4 + reply.len();
            if len > max_frame_bytes {
                // Report the required length without copying an undeliverable service reply.
                return Ok(len);
            }
            encode_upstream_reply_into(tx_buf, version, req_id, &reply)
        }
    }?;
    Ok(tx_buf.len())
}

#[inline]
fn decode_u64_slice_into(raw: &[u8], count: usize, out: &mut Vec<u64>) {
    out.clear();
    out.reserve(count);
    for i in 0..count {
        let base = i * 8;
        let v = u64::from_le_bytes([
            raw[base],
            raw[base + 1],
            raw[base + 2],
            raw[base + 3],
            raw[base + 4],
            raw[base + 5],
            raw[base + 6],
            raw[base + 7],
        ]);
        out.push(v);
    }
}
