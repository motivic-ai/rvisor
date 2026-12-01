#![forbid(unsafe_code)]

//! Same-run head-to-head benchmark comparing batched `Ring` (`RingAppend`/`RingFetch`)
//! and `Queue` (`QueuePut`/`QueueGet`/`QueueAck`) traffic on:
//!
//! 1. **Baseline `RVDT` v1** — 24-byte LE header (`<4sHHHHQI`, `magic="RVDT"`) over
//!    persistent loopback TCP (`TCP_NODELAY`), exact payloads from `data_client.py`.
//! 2. **Unified `RVRP` v2 (plaintext)** — 16-byte LE header (`FLAG_NO_META | FLAG_HALF_CLOSE`
//!    on `OPEN`, `DATA | FLAG_HALF_CLOSE | FLAG_END_STREAM` on reply) over `RvrpServer` +
//!    `ClientConn` on loopback TCP (`TCP_NODELAY`) with identical payloads and in-memory
//!    Ring/Queue state machine.
//! 3. **Unified `RVRP` v2 (TLS 1.3)** — identical workload over `rustls` TLS 1.3 (`ring`).
//! 4. **Unified `RVRP` v2 (16-stream multiplexed on 1 TCP connection)** — showing
//!    interleaved concurrent throughput without connection pooling.
//!
//! Run optimised:
//! ```sh
//! cargo bench -p rvisor-rpc --bench rvrp_vs_rvdt
//! ```

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, RequestContext, RpcError, RpcHandler, RvrpServer,
    RvrpServerConfig, StatusCode, SyncClientConn, WireBuf, WireCursor, build_client_tls_config,
    build_server_tls_config, data_method_id,
};

// Exact RVDT opcodes from `python/src/rvisor/data_client.py`
const OP_RING_APPEND: u16 = 0x0101;
const OP_RING_FETCH: u16 = 0x0102;
const OP_QUEUE_PUT: u16 = 0x0201;
const OP_QUEUE_GET: u16 = 0x0202;
const OP_QUEUE_ACK: u16 = 0x0203;

const RVDT_MAGIC: [u8; 4] = *b"RVDT";
const RVDT_HEADER_LEN: usize = 24;
const RVDT_FLAG_RESPONSE: u16 = 0x0001;

const BATCH_ITEMS: usize = 64;
const ITEM_BYTES: usize = 256;
const WARMUP_ITERS: usize = 100;
const MEASURED_ITERS: usize = 1_500;
const TRIALS: usize = 3;

// ============================================================================
// Shared in-memory Ring + Queue engine (identical for both RVDT and RVRP)
// ============================================================================

struct BenchDataEngine {
    ring: Mutex<RingState>,
    queue: Mutex<QueueState>,
}

struct RingState {
    cap: usize,
    base_seq: u64,
    items: VecDeque<Vec<u8>>,
}

struct QueueState {
    next_seq: u64,
    next_token: u64,
    ready: VecDeque<(u64, Vec<u8>)>,
    inflight: usize,
}

impl BenchDataEngine {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ring: Mutex::new(RingState {
                cap: 4096,
                base_seq: 0,
                items: VecDeque::with_capacity(4096),
            }),
            queue: Mutex::new(QueueState {
                next_seq: 1,
                next_token: 1,
                ready: VecDeque::with_capacity(4096),
                inflight: 0,
            }),
        })
    }

    fn dispatch(&self, opcode: u16, req: &[u8]) -> Result<Vec<u8>, RpcError> {
        let mut cur = WireCursor::new(req);
        match opcode {
            OP_RING_APPEND => {
                let _obj_id = cur.read_u64()?;
                let count = cur.read_u32()? as usize;
                let mut r = self.ring.lock().unwrap();
                let first = r.base_seq + r.items.len() as u64;
                for _ in 0..count {
                    let b = cur.read_bytes()?;
                    if r.items.len() == r.cap {
                        r.items.pop_front();
                        r.base_seq += 1;
                    }
                    r.items.push_back(b);
                }
                let tail = r.base_seq + r.items.len() as u64;
                let last = tail.saturating_sub(1);
                let mut wb = WireBuf::with_capacity(24);
                wb.put_u64(first);
                wb.put_u64(last);
                wb.put_u64(tail);
                Ok(wb.into_vec())
            }
            OP_RING_FETCH => {
                let _obj_id = cur.read_u64()?;
                let _reader = cur.read_string()?;
                let from_seq = cur.read_u64()?;
                let max_items = cur.read_u32()? as usize;
                let _max_bytes = cur.read_u32()?;
                let _wait_ms = cur.read_u32()?;
                let r = self.ring.lock().unwrap();
                let tail = r.base_seq + r.items.len() as u64;
                let start_seq = from_seq.max(r.base_seq).min(tail);
                let start_idx = (start_seq - r.base_seq) as usize;
                let avail = r.items.len().saturating_sub(start_idx);
                let take = avail.min(max_items);
                let mut wb = WireBuf::with_capacity(20 + take * (ITEM_BYTES + 12));
                wb.put_u64(start_seq + take as u64);
                wb.put_u64(tail);
                wb.put_u32(take as u32);
                for i in 0..take {
                    wb.put_u64(start_seq + i as u64);
                    wb.put_bytes(&r.items[start_idx + i]);
                }
                Ok(wb.into_vec())
            }
            OP_QUEUE_PUT => {
                let _obj_id = cur.read_u64()?;
                let _max_wait_ms = cur.read_u64()?;
                let count = cur.read_u32()? as usize;
                let mut q = self.queue.lock().unwrap();
                let first = q.next_seq;
                for _ in 0..count {
                    let b = cur.read_bytes()?;
                    let seq = q.next_seq;
                    q.next_seq += 1;
                    q.ready.push_back((seq, b));
                }
                let last = q.next_seq.saturating_sub(1);
                let backlog = q.ready.len() as u64;
                let mut wb = WireBuf::with_capacity(24);
                wb.put_u64(first);
                wb.put_u64(last);
                wb.put_u64(backlog);
                Ok(wb.into_vec())
            }
            OP_QUEUE_GET => {
                let _obj_id = cur.read_u64()?;
                let _consumer = cur.read_string()?;
                let max_items = cur.read_u32()? as usize;
                let _wait_ms = cur.read_u32()?;
                let _vis_ms = cur.read_u64()?;
                let auto_ack = cur.read_bool()?;
                let mut q = self.queue.lock().unwrap();
                let take = q.ready.len().min(max_items);
                let mut wb = WireBuf::with_capacity(4 + take * (ITEM_BYTES + 24));
                wb.put_u32(take as u32);
                for _ in 0..take {
                    let (seq, payload) = q.ready.pop_front().unwrap();
                    let tok = q.next_token;
                    q.next_token += 1;
                    if !auto_ack {
                        q.inflight += 1;
                    }
                    wb.put_u64(seq);
                    wb.put_u64(tok);
                    wb.put_u32(1); // delivery_count
                    wb.put_bytes(&payload);
                }
                Ok(wb.into_vec())
            }
            OP_QUEUE_ACK => {
                let _obj_id = cur.read_u64()?;
                let count = cur.read_u32()? as usize;
                for _ in 0..count {
                    let _tok = cur.read_u64()?;
                }
                let mut q = self.queue.lock().unwrap();
                q.inflight = q.inflight.saturating_sub(count);
                let mut wb = WireBuf::with_capacity(4);
                wb.put_u32(count as u32);
                Ok(wb.into_vec())
            }
            other => Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown opcode 0x{other:04x}"),
            )),
        }
    }
}

struct RvrpDataHandler {
    engine: Arc<BenchDataEngine>,
}

impl RpcHandler for RvrpDataHandler {
    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        let opcode = ctx.method_id & 0x0FFF;
        self.engine.dispatch(opcode, req_body)
    }
}

// ============================================================================
// Baseline RVDT v1 server & client (exact 24-byte `<4sHHHHQI` framing)
// ============================================================================

fn rvdt_encode_header(opcode: u16, flags: u16, status: u16, stream_id: u64, plen: u32) -> [u8; 24] {
    let mut h = [0u8; RVDT_HEADER_LEN];
    h[0..4].copy_from_slice(&RVDT_MAGIC);
    h[4..6].copy_from_slice(&opcode.to_le_bytes());
    h[6..8].copy_from_slice(&flags.to_le_bytes());
    h[8..10].copy_from_slice(&status.to_le_bytes());
    h[10..12].copy_from_slice(&0u16.to_le_bytes());
    h[12..20].copy_from_slice(&stream_id.to_le_bytes());
    h[20..24].copy_from_slice(&plen.to_le_bytes());
    h
}

struct RvdtServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RvdtServer {
    fn start(engine: Arc<BenchDataEngine>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind RVDT bench server");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_nonblocking(false);
                        let eng = Arc::clone(&engine);
                        workers.push(thread::spawn(move || {
                            let mut hdr = [0u8; RVDT_HEADER_LEN];
                            let mut req_buf = Vec::with_capacity(32768);
                            let mut out_buf = Vec::with_capacity(32768);
                            loop {
                                if stream.read_exact(&mut hdr).is_err() {
                                    break;
                                }
                                if hdr[0..4] != RVDT_MAGIC {
                                    break;
                                }
                                let opcode = u16::from_le_bytes([hdr[4], hdr[5]]);
                                let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
                                let plen = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]])
                                    as usize;
                                req_buf.resize(plen, 0);
                                if plen > 0 && stream.read_exact(&mut req_buf).is_err() {
                                    break;
                                }
                                let (status, resp) = match eng.dispatch(opcode, &req_buf) {
                                    Ok(v) => (0u16, v),
                                    Err(_) => (19u16, Vec::new()),
                                };
                                let rh = rvdt_encode_header(
                                    opcode,
                                    RVDT_FLAG_RESPONSE,
                                    status,
                                    stream_id,
                                    resp.len() as u32,
                                );
                                out_buf.clear();
                                out_buf.extend_from_slice(&rh);
                                out_buf.extend_from_slice(&resp);
                                if stream.write_all(&out_buf).is_err() {
                                    break;
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            drop(listener);
            for w in workers {
                let _ = w.join();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for RvdtServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct RvdtClient {
    stream: TcpStream,
    next_stream_id: u64,
    tx_buf: Vec<u8>,
    rx_buf: Vec<u8>,
}

impl RvdtClient {
    fn connect(addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(addr).expect("connect RVDT bench client");
        stream.set_nodelay(true).unwrap();
        Self {
            stream,
            next_stream_id: 1,
            tx_buf: Vec::with_capacity(32768),
            rx_buf: Vec::with_capacity(32768),
        }
    }

    fn call(&mut self, opcode: u16, body: &[u8]) -> &[u8] {
        let sid = self.next_stream_id;
        self.next_stream_id += 1;
        let hdr = rvdt_encode_header(opcode, 0, 0, sid, body.len() as u32);
        self.tx_buf.clear();
        self.tx_buf.extend_from_slice(&hdr);
        self.tx_buf.extend_from_slice(body);
        self.stream.write_all(&self.tx_buf).unwrap();

        let mut rh = [0u8; RVDT_HEADER_LEN];
        self.stream.read_exact(&mut rh).unwrap();
        assert_eq!(&rh[0..4], &RVDT_MAGIC);
        let status = u16::from_le_bytes([rh[8], rh[9]]);
        assert_eq!(status, 0);
        let plen = u32::from_le_bytes([rh[20], rh[21], rh[22], rh[23]]) as usize;
        self.rx_buf.resize(plen, 0);
        if plen > 0 {
            self.stream.read_exact(&mut self.rx_buf).unwrap();
        }
        &self.rx_buf
    }
}

// ============================================================================
// Payload builders (identical bytes sent over RVDT and RVRP)
// ============================================================================

fn build_ring_append_payload(obj_id: u64, batch: usize, item_bytes: usize) -> Vec<u8> {
    let mut wb = WireBuf::with_capacity(12 + batch * (4 + item_bytes));
    wb.put_u64(obj_id);
    wb.put_u32(batch as u32);
    let item = vec![0x5Au8; item_bytes];
    for _ in 0..batch {
        wb.put_bytes(&item);
    }
    wb.into_vec()
}

fn build_ring_fetch_payload(obj_id: u64, from_seq: u64, max_items: u32) -> Vec<u8> {
    let mut wb = WireBuf::with_capacity(40);
    wb.put_u64(obj_id);
    wb.put_str("bench-reader");
    wb.put_u64(from_seq);
    wb.put_u32(max_items);
    wb.put_u32(0);
    wb.put_u32(0);
    wb.into_vec()
}

fn build_queue_put_payload(obj_id: u64, batch: usize, item_bytes: usize) -> Vec<u8> {
    let mut wb = WireBuf::with_capacity(20 + batch * (4 + item_bytes));
    wb.put_u64(obj_id);
    wb.put_u64(0); // max_wait_ms
    wb.put_u32(batch as u32);
    let item = vec![0xABu8; item_bytes];
    for _ in 0..batch {
        wb.put_bytes(&item);
    }
    wb.into_vec()
}

fn build_queue_get_payload(obj_id: u64, max_items: u32) -> Vec<u8> {
    let mut wb = WireBuf::with_capacity(48);
    wb.put_u64(obj_id);
    wb.put_str("bench-consumer");
    wb.put_u32(max_items);
    wb.put_u32(0);
    wb.put_u64(30_000);
    wb.put_bool(false);
    wb.into_vec()
}

fn build_queue_ack_payload(obj_id: u64, get_resp: &[u8]) -> Vec<u8> {
    let mut cur = WireCursor::new(get_resp);
    let count = cur.read_u32().unwrap() as usize;
    let mut wb = WireBuf::with_capacity(12 + count * 8);
    wb.put_u64(obj_id);
    wb.put_u32(count as u32);
    for _ in 0..count {
        let _seq = cur.read_u64().unwrap();
        let tok = cur.read_u64().unwrap();
        let _deliv = cur.read_u32().unwrap();
        let _payload = cur.read_bytes_slice().unwrap();
        wb.put_u64(tok);
    }
    wb.into_vec()
}

// ============================================================================
// Stats & benchmark runners
// ============================================================================

struct BenchResult {
    p50_us: f64,
    p99_us: f64,
    ops_per_sec: f64,
    items_per_sec: f64,
}

fn summarize(
    mut samples_ns: Vec<u64>,
    total_elapsed: Duration,
    items_per_op: usize,
) -> BenchResult {
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let p50_us = samples_ns[n / 2] as f64 / 1_000.0;
    let p99_us = samples_ns[(n * 99) / 100] as f64 / 1_000.0;
    let secs = total_elapsed.as_secs_f64();
    let ops_per_sec = n as f64 / secs;
    BenchResult {
        p50_us,
        p99_us,
        ops_per_sec,
        items_per_sec: ops_per_sec * items_per_op as f64,
    }
}

fn run_ring_bench_rvdt(client: &mut RvdtClient) -> (BenchResult, BenchResult) {
    let append_req = build_ring_append_payload(1, BATCH_ITEMS, ITEM_BYTES);
    for _ in 0..WARMUP_ITERS {
        let resp = client.call(OP_RING_APPEND, &append_req);
        let mut c = WireCursor::new(resp);
        let next_seq = c.read_u64().unwrap();
        let fetch_req = build_ring_fetch_payload(1, next_seq, BATCH_ITEMS as u32);
        let _ = client.call(OP_RING_FETCH, &fetch_req);
    }

    let mut append_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut fetch_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut append_total = Duration::ZERO;
    let mut fetch_total = Duration::ZERO;

    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let resp = client.call(OP_RING_APPEND, &append_req);
        let dt = t0.elapsed();
        append_total += dt;
        append_lat.push(dt.as_nanos() as u64);
        let mut c = WireCursor::new(resp);
        let next_seq = c.read_u64().unwrap();

        let fetch_req = build_ring_fetch_payload(1, next_seq, BATCH_ITEMS as u32);
        let t1 = Instant::now();
        let fresp = client.call(OP_RING_FETCH, &fetch_req);
        let dt2 = t1.elapsed();
        fetch_total += dt2;
        fetch_lat.push(dt2.as_nanos() as u64);
        debug_assert!(!fresp.is_empty());
    }
    (
        summarize(append_lat, append_total, BATCH_ITEMS),
        summarize(fetch_lat, fetch_total, BATCH_ITEMS),
    )
}

fn run_ring_bench_rvrp_sync(client: &mut SyncClientConn) -> (BenchResult, BenchResult) {
    let opts = CallOptions::default();
    let append_req = build_ring_append_payload(1, BATCH_ITEMS, ITEM_BYTES);
    let m_append = data_method_id(OP_RING_APPEND);
    let m_fetch = data_method_id(OP_RING_FETCH);

    for _ in 0..WARMUP_ITERS {
        let resp = client
            .call_unary_slice(m_append, &append_req, &opts)
            .unwrap();
        let mut c = WireCursor::new(resp);
        let first_seq = c.read_u64().unwrap();
        let fetch_req = build_ring_fetch_payload(1, first_seq, BATCH_ITEMS as u32);
        let _ = client.call_unary_slice(m_fetch, &fetch_req, &opts).unwrap();
    }

    let mut append_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut fetch_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut append_total = Duration::ZERO;
    let mut fetch_total = Duration::ZERO;

    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let resp = client
            .call_unary_slice(m_append, &append_req, &opts)
            .unwrap();
        let dt = t0.elapsed();
        append_total += dt;
        append_lat.push(dt.as_nanos() as u64);
        let mut c = WireCursor::new(resp);
        let first_seq = c.read_u64().unwrap();

        let fetch_req = build_ring_fetch_payload(1, first_seq, BATCH_ITEMS as u32);
        let t1 = Instant::now();
        let fresp = client.call_unary_slice(m_fetch, &fetch_req, &opts).unwrap();
        let dt2 = t1.elapsed();
        fetch_total += dt2;
        fetch_lat.push(dt2.as_nanos() as u64);
        debug_assert!(!fresp.is_empty());
    }
    (
        summarize(append_lat, append_total, BATCH_ITEMS),
        summarize(fetch_lat, fetch_total, BATCH_ITEMS),
    )
}

fn run_queue_bench_rvrp_sync(client: &mut SyncClientConn) -> (BenchResult, BenchResult) {
    let opts = CallOptions::default();
    let put_req = build_queue_put_payload(2, BATCH_ITEMS, ITEM_BYTES);
    let get_req = build_queue_get_payload(2, BATCH_ITEMS as u32);
    let m_put = data_method_id(OP_QUEUE_PUT);
    let m_get = data_method_id(OP_QUEUE_GET);
    let m_ack = data_method_id(OP_QUEUE_ACK);

    for _ in 0..WARMUP_ITERS {
        let _ = client.call_unary_slice(m_put, &put_req, &opts).unwrap();
        let gresp = client
            .call_unary_slice(m_get, &get_req, &opts)
            .unwrap()
            .to_vec();
        let ack_req = build_queue_ack_payload(2, &gresp);
        let _ = client.call_unary_slice(m_ack, &ack_req, &opts).unwrap();
    }

    let mut put_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut get_ack_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut put_total = Duration::ZERO;
    let mut ga_total = Duration::ZERO;

    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let _ = client.call_unary_slice(m_put, &put_req, &opts).unwrap();
        let dt = t0.elapsed();
        put_total += dt;
        put_lat.push(dt.as_nanos() as u64);

        let t1 = Instant::now();
        let gresp = client
            .call_unary_slice(m_get, &get_req, &opts)
            .unwrap()
            .to_vec();
        let ack_req = build_queue_ack_payload(2, &gresp);
        let _ = client.call_unary_slice(m_ack, &ack_req, &opts).unwrap();
        let dt2 = t1.elapsed();
        ga_total += dt2;
        get_ack_lat.push(dt2.as_nanos() as u64);
    }
    (
        summarize(put_lat, put_total, BATCH_ITEMS),
        summarize(get_ack_lat, ga_total, BATCH_ITEMS),
    )
}

fn run_queue_bench_rvdt(client: &mut RvdtClient) -> (BenchResult, BenchResult) {
    let put_req = build_queue_put_payload(2, BATCH_ITEMS, ITEM_BYTES);
    let get_req = build_queue_get_payload(2, BATCH_ITEMS as u32);
    for _ in 0..WARMUP_ITERS {
        let _ = client.call(OP_QUEUE_PUT, &put_req);
        let gresp = client.call(OP_QUEUE_GET, &get_req).to_vec();
        let ack_req = build_queue_ack_payload(2, &gresp);
        let _ = client.call(OP_QUEUE_ACK, &ack_req);
    }

    let mut put_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut get_ack_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut put_total = Duration::ZERO;
    let mut ga_total = Duration::ZERO;

    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let _ = client.call(OP_QUEUE_PUT, &put_req);
        let dt = t0.elapsed();
        put_total += dt;
        put_lat.push(dt.as_nanos() as u64);

        let t1 = Instant::now();
        let gresp = client.call(OP_QUEUE_GET, &get_req).to_vec();
        let ack_req = build_queue_ack_payload(2, &gresp);
        let _ = client.call(OP_QUEUE_ACK, &ack_req);
        let dt2 = t1.elapsed();
        ga_total += dt2;
        get_ack_lat.push(dt2.as_nanos() as u64);
    }
    (
        summarize(put_lat, put_total, BATCH_ITEMS),
        summarize(get_ack_lat, ga_total, BATCH_ITEMS),
    )
}

fn run_ring_bench_rvrp(conn: &ClientConn) -> (BenchResult, BenchResult) {
    let opts = CallOptions::default();
    let append_req = build_ring_append_payload(1, BATCH_ITEMS, ITEM_BYTES);
    let m_append = data_method_id(OP_RING_APPEND);
    let m_fetch = data_method_id(OP_RING_FETCH);

    for _ in 0..WARMUP_ITERS {
        let resp = conn.call_unary(m_append, &append_req, &opts).unwrap();
        let mut c = WireCursor::new(&resp);
        let first_seq = c.read_u64().unwrap();
        let fetch_req = build_ring_fetch_payload(1, first_seq, BATCH_ITEMS as u32);
        let _ = conn.call_unary(m_fetch, &fetch_req, &opts).unwrap();
    }

    let mut append_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut fetch_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut append_total = Duration::ZERO;
    let mut fetch_total = Duration::ZERO;

    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let resp = conn.call_unary(m_append, &append_req, &opts).unwrap();
        let dt = t0.elapsed();
        append_total += dt;
        append_lat.push(dt.as_nanos() as u64);
        let mut c = WireCursor::new(&resp);
        let first_seq = c.read_u64().unwrap();

        let fetch_req = build_ring_fetch_payload(1, first_seq, BATCH_ITEMS as u32);
        let t1 = Instant::now();
        let fresp = conn.call_unary(m_fetch, &fetch_req, &opts).unwrap();
        let dt2 = t1.elapsed();
        fetch_total += dt2;
        fetch_lat.push(dt2.as_nanos() as u64);
        debug_assert!(!fresp.is_empty());
    }
    (
        summarize(append_lat, append_total, BATCH_ITEMS),
        summarize(fetch_lat, fetch_total, BATCH_ITEMS),
    )
}

fn run_queue_bench_rvrp(conn: &ClientConn) -> (BenchResult, BenchResult) {
    let opts = CallOptions::default();
    let put_req = build_queue_put_payload(2, BATCH_ITEMS, ITEM_BYTES);
    let get_req = build_queue_get_payload(2, BATCH_ITEMS as u32);
    let m_put = data_method_id(OP_QUEUE_PUT);
    let m_get = data_method_id(OP_QUEUE_GET);
    let m_ack = data_method_id(OP_QUEUE_ACK);

    for _ in 0..WARMUP_ITERS {
        let _ = conn.call_unary(m_put, &put_req, &opts).unwrap();
        let gresp = conn.call_unary(m_get, &get_req, &opts).unwrap();
        let ack_req = build_queue_ack_payload(2, &gresp);
        let _ = conn.call_unary(m_ack, &ack_req, &opts).unwrap();
    }

    let mut put_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut get_ack_lat = Vec::with_capacity(MEASURED_ITERS);
    let mut put_total = Duration::ZERO;
    let mut ga_total = Duration::ZERO;

    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let _ = conn.call_unary(m_put, &put_req, &opts).unwrap();
        let dt = t0.elapsed();
        put_total += dt;
        put_lat.push(dt.as_nanos() as u64);

        let t1 = Instant::now();
        let gresp = conn.call_unary(m_get, &get_req, &opts).unwrap();
        let ack_req = build_queue_ack_payload(2, &gresp);
        let _ = conn.call_unary(m_ack, &ack_req, &opts).unwrap();
        let dt2 = t1.elapsed();
        ga_total += dt2;
        get_ack_lat.push(dt2.as_nanos() as u64);
    }
    (
        summarize(put_lat, put_total, BATCH_ITEMS),
        summarize(get_ack_lat, ga_total, BATCH_ITEMS),
    )
}

fn run_mux16_ring_append_rvrp(conn: Arc<ClientConn>) -> (f64, f64) {
    let threads = 16usize;
    let per_thread = 300usize;
    let append_req = Arc::new(build_ring_append_payload(1, BATCH_ITEMS, ITEM_BYTES));
    let m_append = data_method_id(OP_RING_APPEND);
    let t0 = Instant::now();
    let mut handles = Vec::with_capacity(threads);
    for _ in 0..threads {
        let c = Arc::clone(&conn);
        let req = Arc::clone(&append_req);
        handles.push(thread::spawn(move || {
            let opts = CallOptions::default();
            for _ in 0..per_thread {
                let _ = c.call_unary(m_append, &req, &opts).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let total_batches = (threads * per_thread) as f64;
    let batches_s = total_batches / elapsed;
    (batches_s, batches_s * BATCH_ITEMS as f64)
}

// Inline ephemeral 2-cert CA -> Leaf ECDSA P-256 chain for benchmark binary
fn ephemeral_tls_pem() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let rng = SystemRandom::new();
    fn tlv(tag: u8, v: &[u8]) -> Vec<u8> {
        let mut o = vec![tag];
        if v.len() < 0x80 {
            o.push(v.len() as u8);
        } else if v.len() <= 0xff {
            o.push(0x81);
            o.push(v.len() as u8);
        } else {
            o.push(0x82);
            o.push((v.len() >> 8) as u8);
            o.push((v.len() & 0xff) as u8);
        }
        o.extend_from_slice(v);
        o
    }
    fn seq(items: &[Vec<u8>]) -> Vec<u8> {
        let mut b = Vec::new();
        for i in items {
            b.extend_from_slice(i);
        }
        tlv(0x30, &b)
    }
    fn bs(bytes: &[u8], unused: u8) -> Vec<u8> {
        let mut v = vec![unused];
        v.extend_from_slice(bytes);
        tlv(0x03, &v)
    }
    fn pem(lbl: &str, der: &[u8]) -> Vec<u8> {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        let mut i = 0;
        while i < der.len() {
            let n = ((der[i] as u32) << 16)
                | ((*der.get(i + 1).unwrap_or(&0) as u32) << 8)
                | (*der.get(i + 2).unwrap_or(&0) as u32);
            s.push(T[((n >> 18) & 0x3f) as usize] as char);
            s.push(T[((n >> 12) & 0x3f) as usize] as char);
            s.push(if i + 1 < der.len() {
                T[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            s.push(if i + 2 < der.len() {
                T[(n & 0x3f) as usize] as char
            } else {
                '='
            });
            i += 3;
        }
        let mut p = format!("-----BEGIN {lbl}-----\n");
        for c in s.as_bytes().chunks(64) {
            p.push_str(std::str::from_utf8(c).unwrap());
            p.push('\n');
        }
        p.push_str(&format!("-----END {lbl}-----\n"));
        p.into_bytes()
    }
    let sig_alg = seq(&[tlv(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
    let validity = seq(&[tlv(0x17, b"200101000000Z"), tlv(0x17, b"391231235959Z")]);
    let ec_alg = seq(&[
        tlv(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
        tlv(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
    ]);

    let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let ca_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref(), &rng).unwrap();
    let ca_name = seq(&[tlv(
        0x31,
        &seq(&[
            tlv(0x06, &[0x55, 0x04, 0x03]),
            tlv(0x0c, b"rvisor-bench-ca"),
        ]),
    )]);
    let ca_exts = tlv(
        0xa3,
        &seq(&[
            seq(&[
                tlv(0x06, &[0x55, 0x1d, 0x13]),
                tlv(0x01, &[0xff]),
                tlv(0x04, &seq(&[tlv(0x01, &[0xff])])),
            ]),
            seq(&[
                tlv(0x06, &[0x55, 0x1d, 0x0f]),
                tlv(0x01, &[0xff]),
                tlv(0x04, &bs(&[0x04], 2)),
            ]),
        ]),
    );
    let ca_tbs = seq(&[
        tlv(0xa0, &tlv(0x02, &[0x02])),
        tlv(0x02, &[0x01]),
        sig_alg.clone(),
        ca_name.clone(),
        validity.clone(),
        ca_name.clone(),
        seq(&[ec_alg.clone(), bs(ca_kp.public_key().as_ref(), 0)]),
        ca_exts,
    ]);
    let ca_sig = ca_kp.sign(&rng, &ca_tbs).unwrap();
    let ca_der = seq(&[ca_tbs, sig_alg.clone(), bs(ca_sig.as_ref(), 0)]);

    let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
    let leaf_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref(), &rng)
            .unwrap();
    let leaf_name = seq(&[tlv(
        0x31,
        &seq(&[tlv(0x06, &[0x55, 0x04, 0x03]), tlv(0x0c, b"localhost")]),
    )]);
    let leaf_exts = tlv(
        0xa3,
        &seq(&[
            seq(&[
                tlv(0x06, &[0x55, 0x1d, 0x13]),
                tlv(0x01, &[0xff]),
                tlv(0x04, &seq(&[])),
            ]),
            seq(&[
                tlv(0x06, &[0x55, 0x1d, 0x0f]),
                tlv(0x01, &[0xff]),
                tlv(0x04, &bs(&[0x80], 7)),
            ]),
            seq(&[
                tlv(0x06, &[0x55, 0x1d, 0x25]),
                tlv(
                    0x04,
                    &seq(&[tlv(0x06, &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01])]),
                ),
            ]),
            seq(&[
                tlv(0x06, &[0x55, 0x1d, 0x11]),
                tlv(
                    0x04,
                    &seq(&[tlv(0x82, b"localhost"), tlv(0x87, &[127, 0, 0, 1])]),
                ),
            ]),
        ]),
    );
    let leaf_tbs = seq(&[
        tlv(0xa0, &tlv(0x02, &[0x02])),
        tlv(0x02, &[0x02]),
        sig_alg.clone(),
        ca_name,
        validity,
        leaf_name,
        seq(&[ec_alg, bs(leaf_kp.public_key().as_ref(), 0)]),
        leaf_exts,
    ]);
    let leaf_sig = ca_kp.sign(&rng, &leaf_tbs).unwrap();
    let leaf_der = seq(&[leaf_tbs, sig_alg, bs(leaf_sig.as_ref(), 0)]);
    (
        pem("CERTIFICATE", &ca_der),
        pem("CERTIFICATE", &leaf_der),
        pem("PRIVATE KEY", leaf_pkcs8.as_ref()),
    )
}

fn main() {
    println!(
        "=== rvisor-rpc same-run Ring/Queue framing benchmark (RVDT v1 vs unified RVRP v2) ==="
    );
    println!(
        "batch={BATCH_ITEMS} items x {ITEM_BYTES} B ({} KiB payload/batch), warmup={WARMUP_ITERS}, measured={MEASURED_ITERS}/trial, trials={TRIALS}",
        (BATCH_ITEMS * ITEM_BYTES) / 1024
    );
    println!(
        "wire header round-trip: RVDT = 24+24 = 48 B | unified RVRP (FLAG_NO_META) = 16+16 = 32 B (-16 B/RPC)"
    );
    println!();

    let (ca_pem, srv_cert_pem, srv_key_pem) = ephemeral_tls_pem();
    let srv_tls = build_server_tls_config(&srv_cert_pem, &srv_key_pem).expect("server TLS config");
    let cli_tls = build_client_tls_config(&ca_pem).expect("client TLS config");

    for trial in 1..=TRIALS {
        println!("--- Trial {trial}/{TRIALS} ---");

        // 1. Baseline RVDT v1 (24B header, plaintext TCP)
        let rvdt_srv = RvdtServer::start(BenchDataEngine::new());
        let mut rvdt_cli = RvdtClient::connect(rvdt_srv.addr);
        let (rvdt_ra, rvdt_rf) = run_ring_bench_rvdt(&mut rvdt_cli);
        let (rvdt_qp, rvdt_qga) = run_queue_bench_rvdt(&mut rvdt_cli);
        drop(rvdt_cli);
        drop(rvdt_srv);

        // 2. Unified RVRP v2 sync client -> real RvrpServer (16B header + FLAG_NO_META, plaintext TCP)
        let rvrp_sync_srv = RvrpServer::start(
            RvrpServerConfig::default(),
            Arc::new(RvrpDataHandler {
                engine: BenchDataEngine::new(),
            }),
        )
        .expect("start RVRP sync server");
        let mut rvrp_sync_cli =
            SyncClientConn::connect(rvrp_sync_srv.addr(), ClientConnectConfig::default())
                .expect("connect RVRP sync client");
        let (rs_ra, rs_rf) = run_ring_bench_rvrp_sync(&mut rvrp_sync_cli);
        let (rs_qp, rs_qga) = run_queue_bench_rvrp_sync(&mut rvrp_sync_cli);
        drop(rvrp_sync_cli);
        drop(rvrp_sync_srv);

        // 3. Unified RVRP v2 mux ClientConn -> real RvrpServer (16B header + FLAG_NO_META, plaintext TCP)
        let rvrp_plain_srv = RvrpServer::start(
            RvrpServerConfig::default(),
            Arc::new(RvrpDataHandler {
                engine: BenchDataEngine::new(),
            }),
        )
        .expect("start RVRP plaintext server");
        let rvrp_plain_cli =
            ClientConn::connect(rvrp_plain_srv.addr(), ClientConnectConfig::default())
                .expect("connect RVRP plaintext client");
        let (rp_ra, rp_rf) = run_ring_bench_rvrp(&rvrp_plain_cli);
        let (rp_qp, rp_qga) = run_queue_bench_rvrp(&rvrp_plain_cli);
        let (mux_batches_s, mux_items_s) = run_mux16_ring_append_rvrp(Arc::new(rvrp_plain_cli));
        drop(rvrp_plain_srv);

        // 4. Unified RVRP v2 mux ClientConn -> real RvrpServer (16B header + FLAG_NO_META, TLS 1.3)
        let rvrp_tls_srv = RvrpServer::start(
            RvrpServerConfig {
                tls: Some(Arc::clone(&srv_tls)),
                ..RvrpServerConfig::default()
            },
            Arc::new(RvrpDataHandler {
                engine: BenchDataEngine::new(),
            }),
        )
        .expect("start RVRP TLS server");
        let rvrp_tls_cli = ClientConn::connect(
            rvrp_tls_srv.addr(),
            ClientConnectConfig {
                tls: Some(Arc::clone(&cli_tls)),
                tls_server_name: "localhost".to_owned(),
                ..ClientConnectConfig::default()
            },
        )
        .expect("connect RVRP TLS client");
        let (rt_ra, rt_rf) = run_ring_bench_rvrp(&rvrp_tls_cli);
        let (rt_qp, rt_qga) = run_queue_bench_rvrp(&rvrp_tls_cli);
        drop(rvrp_tls_cli);
        drop(rvrp_tls_srv);

        println!(
            "{:<24} | {:>10} | {:>10} | {:>12} | {:>14}",
            "Workload / Transport", "p50 (us)", "p99 (us)", "batches/s", "items/s"
        );
        let rows = [
            ("RingAppend  RVDT-24B", &rvdt_ra),
            ("RingAppend  RVRP-sync", &rs_ra),
            ("RingAppend  RVRP-mux1", &rp_ra),
            ("RingAppend  RVRP-TLS13", &rt_ra),
            ("RingFetch   RVDT-24B", &rvdt_rf),
            ("RingFetch   RVRP-sync", &rs_rf),
            ("RingFetch   RVRP-mux1", &rp_rf),
            ("RingFetch   RVRP-TLS13", &rt_rf),
            ("QueuePut    RVDT-24B", &rvdt_qp),
            ("QueuePut    RVRP-sync", &rs_qp),
            ("QueuePut    RVRP-mux1", &rp_qp),
            ("QueuePut    RVRP-TLS13", &rt_qp),
            ("QueueGetAck RVDT-24B", &rvdt_qga),
            ("QueueGetAck RVRP-sync", &rs_qga),
            ("QueueGetAck RVRP-mux1", &rp_qga),
            ("QueueGetAck RVRP-TLS13", &rt_qga),
        ];
        for (label, r) in rows {
            println!(
                "{:<24} | {:>10.1} | {:>10.1} | {:>12.0} | {:>14.0}",
                label, r.p50_us, r.p99_us, r.ops_per_sec, r.items_per_sec
            );
        }
        println!(
            "RingAppend  RVRP-mux16   | (16 concurrent streams on 1 conn): {:>10.0} batches/s | {:>12.0} items/s",
            mux_batches_s, mux_items_s
        );
        println!();
    }
}
