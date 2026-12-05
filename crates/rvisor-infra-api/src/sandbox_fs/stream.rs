//! Chunked HTTP/1.1 streaming relays for `GET /v1/sandboxes/<id>/fs/file`
//! (raw `application/octet-stream`) and `GET /v1/sandboxes/<id>/fs/watch`
//! (`application/x-ndjson`).

use std::io::{self, ErrorKind, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rvisor_protocol::WorkerMessage;

use crate::worker_rpc::{
    WorkerMessagePoll, WorkerStream, poll_next_worker_message, read_next_worker_message,
    write_worker_message,
};

use super::watch_event_to_json;

const READ_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const WATCH_POLL_TIMEOUT: Duration = Duration::from_millis(500);
const WATCH_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const WATCH_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Open worker read stream handed off after writing the `200 OK` chunked head.
#[derive(Debug)]
pub(crate) struct FsReadStream {
    worker: WorkerStream,
    stream_id: u64,
}

impl FsReadStream {
    pub(crate) fn new(worker: WorkerStream, stream_id: u64) -> Self {
        Self { worker, stream_id }
    }
}

/// Open worker watch stream handed off after writing the `200 OK` NDJSON chunked head.
#[derive(Debug)]
pub(crate) struct FsWatchStream {
    worker: WorkerStream,
    watch_id: u64,
    corr_id: u64,
}

impl FsWatchStream {
    pub(crate) fn new(worker: WorkerStream, watch_id: u64, corr_id: u64) -> Self {
        Self {
            worker,
            watch_id,
            corr_id,
        }
    }
}

/// Relay raw file bytes from `WorkerMessage::FsDataChunk` frames to the HTTP client
/// using HTTP/1.1 chunked transfer encoding until `eof == true`.
pub(crate) fn relay_read(mut fs_read: FsReadStream, mut client: TcpStream, stop: &AtomicBool) {
    let _ = client.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let mut clean_eof = false;

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match read_next_worker_message(&mut fs_read.worker, READ_CHUNK_TIMEOUT, stop) {
            Ok(Some((
                _,
                WorkerMessage::FsDataChunk {
                    stream_id,
                    data,
                    eof,
                },
            ))) if stream_id == fs_read.stream_id => {
                if !data.is_empty() && write_http_chunk(&mut client, &data).is_err() {
                    break;
                }
                if eof {
                    clean_eof = true;
                    break;
                }
            }
            Ok(Some((_, WorkerMessage::FsResponse(_)))) | Ok(None) | Err(_) => {
                break;
            }
            Ok(Some(_)) => continue,
        }
    }

    if clean_eof {
        let _ = write_http_final_chunk(&mut client);
    }
    let _ = client.shutdown(Shutdown::Both);
}

/// Relay `WorkerMessage::FsWatchEvent` frames to the HTTP client as NDJSON lines
/// (`application/x-ndjson`, chunked transfer encoding) until the client disconnects,
/// the worker closes the watch, or `stop` is signaled.
pub(crate) fn relay_watch(mut fs_watch: FsWatchStream, mut client: TcpStream, stop: &AtomicBool) {
    let _ = client.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let mut worker_eof = false;

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match poll_next_worker_message(
            &mut fs_watch.worker,
            WATCH_POLL_TIMEOUT,
            WATCH_FRAME_TIMEOUT,
            stop,
        ) {
            Ok(WorkerMessagePoll::Frame(_, msg)) => {
                if let WorkerMessage::FsWatchEvent(event) = *msg
                    && event.watch_id == fs_watch.watch_id
                {
                    let mut line = watch_event_to_json(&event).to_json_string();
                    line.push('\n');
                    if write_http_chunk(&mut client, line.as_bytes()).is_err() {
                        break;
                    }
                }
            }
            Ok(WorkerMessagePoll::Eof) => {
                worker_eof = true;
                break;
            }
            Ok(WorkerMessagePoll::IdleTimeout) => {
                // Safe frame-boundary idle tick: check if client disconnected.
                if client_disconnected(&client) {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let _ = write_worker_message(
        &mut fs_watch.worker,
        &WorkerMessage::FsWatchClose {
            watch_id: fs_watch.watch_id,
        },
        fs_watch.corr_id,
        WATCH_CLOSE_TIMEOUT,
    );
    if worker_eof {
        let _ = write_http_final_chunk(&mut client);
    }
    let _ = client.shutdown(Shutdown::Both);
}

fn client_disconnected(client: &TcpStream) -> bool {
    let _ = client.set_nonblocking(true);
    let mut probe = [0u8; 1];
    let disconnected = match client.peek(&mut probe) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) if e.kind() == ErrorKind::WouldBlock => false,
        Err(_) => true,
    };
    let _ = client.set_nonblocking(false);
    disconnected
}

fn write_http_chunk(writer: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let header = format!("{:x}\r\n", data.len());
    write_all_retry(writer, header.as_bytes())?;
    write_all_retry(writer, data)?;
    write_all_retry(writer, b"\r\n")?;
    writer.flush()
}

fn write_http_final_chunk(writer: &mut TcpStream) -> io::Result<()> {
    write_all_retry(writer, b"0\r\n\r\n")?;
    writer.flush()
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write HTTP chunk",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
