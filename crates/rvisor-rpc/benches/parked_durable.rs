#![forbid(unsafe_code)]

//! Pipelined `FLAG_DURABLE` bursts against a handler that must commit before it can reply
//! (write-ahead log before mutate), so it parks every durable call. Same run, same clients
//! (`SyncClientConn::call_unary_batch`, 16 calls per wave), three handlers:
//!
//! - `worker`: parked calls go to one worker thread per connection, which commits what it
//!   has gathered and finishes the responders. Two thread hops per wave. This is what a
//!   handler had to do while `flush_durable_batch` did not run for parked calls.
//! - `hook`: parked calls stay on the connection thread; `flush_durable_batch` commits the
//!   read chunk once and finishes the responders there. No hop.
//! - `inline`: replies `Ready` before the commit and commits in `flush_durable_batch`. Not
//!   available to a log-first service; it shows what parking itself costs.
//!
//! `mem` commits nothing; `fdatasync` appends the burst to a file in a fresh temporary
//! directory and calls `fdatasync` once per commit.
//!
//! `wake` is the long-poll shape: one parked call, finished from another connection's thread.
//!
//! ```sh
//! cargo bench -p rvisor-rpc --bench parked_durable
//! ```

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_rpc::{
    CURRENT_PROTOCOL_VERSION, CallOptions, ClientConnectConfig, DEFAULT_CONN_WINDOW,
    DEFAULT_MAX_MSG_BYTES, DEFAULT_STREAM_WINDOW, FLAG_HALF_CLOSE, FLAG_NO_META, FRAME_DATA,
    FRAME_HEADER_LEN, FRAME_HELLO, FRAME_OPEN, FrameHeader, HelloPayload, LazyResponder,
    MIN_PROTOCOL_VERSION, RequestContext, RpcError, RpcHandler, RvrpServer, RvrpServerConfig,
    StatusCode, SyncClientConn, UnaryAction, UnaryCall, UnaryResponder, data_method_id,
};

const METHOD_ADD: u16 = data_method_id(0x01);
const METHOD_PARK: u16 = data_method_id(0x02);
const METHOD_WAKE: u16 = data_method_id(0x03);

const PIPELINE: usize = 16;
const RECORD_BYTES: usize = 32;
const WARMUP: Duration = Duration::from_millis(300);
const MEASURE: Duration = Duration::from_millis(1500);
const WAKE_WARMUP: u64 = 200;
const WAKES: u64 = 2000;
const TRIALS: usize = 3;

const WARMING: u8 = 0;
const MEASURING: u8 = 1;
const STOPPED: u8 = 2;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Worker,
    Hook,
    Inline,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Hook => "hook",
            Self::Inline => "inline",
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvrpc-parked-durable-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Wal(Option<File>);

impl Wal {
    fn commit(&mut self, records: usize) {
        if let Some(f) = &mut self.0 {
            f.write_all(&vec![0u8; records * RECORD_BYTES])
                .expect("wal write");
            f.sync_data().expect("fdatasync");
        }
    }
}

type Parked = (UnaryResponder, u64);

struct State {
    mode: Mode,
    wal_dir: Option<PathBuf>,
    wal_files: AtomicU64,
    counter: AtomicU64,
    commits: AtomicU64,
    workers: Mutex<Vec<JoinHandle<()>>>,
    long_poll: Mutex<Option<UnaryResponder>>,
    long_polls: AtomicU64,
}

impl State {
    fn new(mode: Mode, wal_dir: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            mode,
            wal_dir,
            wal_files: AtomicU64::new(0),
            counter: AtomicU64::new(0),
            commits: AtomicU64::new(0),
            workers: Mutex::new(Vec::new()),
            long_poll: Mutex::new(None),
            long_polls: AtomicU64::new(0),
        })
    }

    fn open_wal(&self) -> Wal {
        Wal(self.wal_dir.as_ref().map(|dir| {
            let n = self.wal_files.fetch_add(1, Ordering::Relaxed);
            File::create(dir.join(format!("wal-{n}"))).expect("create wal")
        }))
    }

    fn add(&self, delta: u64) -> [u8; 8] {
        (self.counter.fetch_add(delta, Ordering::Relaxed) + delta).to_le_bytes()
    }

    fn commit_and_finish(&self, wal: &mut Wal, calls: &mut Vec<Parked>) {
        wal.commit(calls.len());
        self.commits.fetch_add(1, Ordering::Relaxed);
        for (responder, delta) in calls.drain(..) {
            responder.finish_ok(&self.add(delta));
        }
    }
}

#[derive(Default)]
struct Worker {
    queue: Mutex<(Vec<Parked>, bool)>,
    cv: Condvar,
}

impl Worker {
    fn spawn(state: &Arc<State>) -> Arc<Self> {
        let worker = Arc::new(Self::default());
        let (w, s) = (Arc::clone(&worker), Arc::clone(state));
        let handle = thread::spawn(move || w.run(&s));
        state.workers.lock().unwrap().push(handle);
        worker
    }

    fn push(&self, call: Parked) {
        self.queue.lock().unwrap().0.push(call);
        self.cv.notify_one();
    }

    fn close(&self) {
        self.queue.lock().unwrap().1 = true;
        self.cv.notify_one();
    }

    fn run(&self, state: &State) {
        let mut wal = state.open_wal();
        let mut batch = Vec::new();
        loop {
            {
                let mut q = self.queue.lock().unwrap();
                while q.0.is_empty() && !q.1 {
                    q = self.cv.wait(q).unwrap();
                }
                if q.1 {
                    return;
                }
                batch.append(&mut q.0);
            }
            // The rest of the burst may still be arriving from the same read chunk.
            loop {
                thread::yield_now();
                let mut q = self.queue.lock().unwrap();
                if q.0.is_empty() {
                    break;
                }
                batch.append(&mut q.0);
            }
            state.commit_and_finish(&mut wal, &mut batch);
        }
    }
}

struct Conn {
    wal: Wal,
    parked: Vec<Parked>,
    ready: usize,
    worker: Option<Arc<Worker>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(w) = &self.worker {
            w.close();
        }
    }
}

thread_local! {
    static CONN: RefCell<Option<Conn>> = const { RefCell::new(None) };
}

struct Handler(Arc<State>);

impl Handler {
    fn new_conn(&self) -> Conn {
        let worker = (self.0.mode == Mode::Worker).then(|| Worker::spawn(&self.0));
        Conn {
            wal: self.0.open_wal(),
            parked: Vec::with_capacity(PIPELINE),
            ready: 0,
            worker,
        }
    }
}

impl RpcHandler for Handler {
    fn handle_unary(&self, ctx: &RequestContext, _req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        Err(RpcError::new(
            StatusCode::Unimplemented,
            format!("method {} needs one OPEN frame", ctx.method_id),
        ))
    }

    fn handle_unary_async(
        &self,
        ctx: &RequestContext,
        req_body: &[u8],
        reply_out: &mut Vec<u8>,
        responder: &LazyResponder<'_>,
    ) -> Result<UnaryAction, RpcError> {
        let state = &self.0;
        match ctx.method_id {
            METHOD_ADD => {
                let delta = req_body
                    .try_into()
                    .map(u64::from_le_bytes)
                    .map_err(|_| RpcError::new(StatusCode::InvalidArgument, "delta is 8 bytes"))?;
                CONN.with(|cell| {
                    let mut slot = cell.borrow_mut();
                    let conn = slot.get_or_insert_with(|| self.new_conn());
                    match &conn.worker {
                        Some(worker) => worker.push((responder.park()?, delta)),
                        None if state.mode == Mode::Hook => {
                            conn.parked.push((responder.park()?, delta));
                        }
                        None => {
                            reply_out.extend_from_slice(&state.add(delta));
                            conn.ready += 1;
                            return Ok(UnaryAction::Ready);
                        }
                    }
                    Ok(UnaryAction::Pending)
                })
            }
            METHOD_PARK => {
                *state.long_poll.lock().unwrap() = Some(responder.park()?);
                state.long_polls.fetch_add(1, Ordering::Release);
                Ok(UnaryAction::Pending)
            }
            METHOD_WAKE => {
                let parked = state.long_poll.lock().unwrap().take();
                parked
                    .ok_or_else(|| RpcError::new(StatusCode::NotFound, "nothing parked"))?
                    .finish_ok(&[]);
                Ok(UnaryAction::Ready)
            }
            other => Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown method {other}"),
            )),
        }
    }

    fn flush_durable_batch(&self) -> Result<(), RpcError> {
        let state = &self.0;
        CONN.with(|cell| {
            let mut slot = cell.borrow_mut();
            let Some(conn) = slot.as_mut() else { return };
            match state.mode {
                Mode::Worker => {}
                Mode::Hook => state.commit_and_finish(&mut conn.wal, &mut conn.parked),
                Mode::Inline => {
                    conn.wal.commit(std::mem::take(&mut conn.ready));
                    state.commits.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Ok(())
    }
}

fn start(state: &Arc<State>) -> RvrpServer {
    RvrpServer::start(
        RvrpServerConfig::default(),
        Arc::new(Handler(Arc::clone(state))),
    )
    .expect("start server")
}

fn stop(mut server: RvrpServer, state: &State) {
    server.shutdown();
    for h in state.workers.lock().unwrap().drain(..) {
        h.join().expect("worker thread");
    }
}

fn percentile_us(sorted: &[Duration], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx].as_secs_f64() * 1e6
}

struct BurstResult {
    calls_per_sec: f64,
    p50_us: f64,
    p99_us: f64,
    calls_per_commit: f64,
}

fn run_burst(mode: Mode, clients: usize, fdatasync: bool) -> BurstResult {
    let dir = fdatasync.then(TempDir::new);
    let state = State::new(mode, dir.as_ref().map(|d| d.0.clone()));
    let server = start(&state);
    let addr = server.addr();
    let phase = Arc::new(AtomicU8::new(WARMING));
    let barrier = Arc::new(Barrier::new(clients + 1));

    let threads: Vec<JoinHandle<(u64, Vec<Duration>)>> = (0..clients)
        .map(|_| {
            let (phase, barrier) = (Arc::clone(&phase), Arc::clone(&barrier));
            thread::spawn(move || {
                let mut cli =
                    SyncClientConn::connect(addr, ClientConnectConfig::default()).expect("connect");
                let opts = CallOptions::default()
                    .with_deadline(Duration::from_secs(30))
                    .with_durable(true);
                let delta = 1u64.to_le_bytes();
                let calls: Vec<UnaryCall<'_>> = (0..PIPELINE)
                    .map(|_| UnaryCall::new(METHOD_ADD, &delta, &opts))
                    .collect();
                let mut waves = 0u64;
                let mut lat = Vec::new();
                barrier.wait();
                loop {
                    let now = phase.load(Ordering::Acquire);
                    if now == STOPPED {
                        return (waves, lat);
                    }
                    let t = Instant::now();
                    let replies = cli.call_unary_batch(&calls).expect("wave");
                    let took = t.elapsed();
                    assert!(replies.iter().all(|r| r.is_ok()), "durable call failed");
                    waves += 1;
                    if now == MEASURING {
                        lat.push(took);
                    }
                }
            })
        })
        .collect();

    barrier.wait();
    thread::sleep(WARMUP);
    phase.store(MEASURING, Ordering::Release);
    let t = Instant::now();
    thread::sleep(MEASURE);
    phase.store(STOPPED, Ordering::Release);
    let elapsed = t.elapsed();

    let mut waves = 0;
    let mut lat = Vec::new();
    for h in threads {
        let (w, l) = h.join().expect("client thread");
        waves += w;
        lat.extend(l);
    }
    stop(server, &state);
    let calls = state.counter.load(Ordering::Relaxed);
    assert_eq!(calls, waves * PIPELINE as u64, "every call applied once");
    lat.sort_unstable();
    BurstResult {
        calls_per_sec: (lat.len() * PIPELINE) as f64 / elapsed.as_secs_f64(),
        p50_us: percentile_us(&lat, 0.50),
        p99_us: percentile_us(&lat, 0.99),
        calls_per_commit: calls as f64 / state.commits.load(Ordering::Relaxed) as f64,
    }
}

fn frame(frame_type: u8, flags: u8, method_id: u16, stream_id: u32, body: &[u8]) -> Vec<u8> {
    let hdr = FrameHeader {
        frame_type,
        flags,
        method_id,
        stream_id,
        payload_len: body.len() as u32,
        aux: if frame_type == FRAME_OPEN { 30_000 } else { 0 },
    };
    [&hdr.encode()[..], body].concat()
}

fn read_frame(raw: &mut TcpStream) -> FrameHeader {
    let mut rh = [0u8; FRAME_HEADER_LEN];
    raw.read_exact(&mut rh).expect("read frame header");
    let hdr = FrameHeader::decode(&rh);
    let mut body = vec![0u8; hdr.payload_len as usize];
    raw.read_exact(&mut body).expect("read frame body");
    hdr
}

fn raw_connect(addr: SocketAddr) -> TcpStream {
    let mut raw = TcpStream::connect(addr).expect("connect");
    raw.set_nodelay(true).expect("nodelay");
    raw.set_read_timeout(Some(Duration::from_secs(30)))
        .expect("read timeout");
    let hello = HelloPayload {
        min_version: MIN_PROTOCOL_VERSION,
        max_version: CURRENT_PROTOCOL_VERSION,
        max_message_bytes: DEFAULT_MAX_MSG_BYTES,
        initial_stream_window: DEFAULT_STREAM_WINDOW,
        initial_conn_window: DEFAULT_CONN_WINDOW,
    }
    .encode();
    raw.write_all(&frame(FRAME_HELLO, 0, 0, 0, &hello))
        .expect("hello");
    assert_eq!(read_frame(&mut raw).frame_type, FRAME_HELLO);
    raw
}

/// Returns `(p50 us, p99 us)` from the `WAKE` request leaving to the parked reply arriving.
fn run_wake() -> (f64, f64) {
    let state = State::new(Mode::Hook, None);
    let server = start(&state);
    let mut parked = raw_connect(server.addr());
    let mut waker = raw_connect(server.addr());
    let inline = FLAG_HALF_CLOSE | FLAG_NO_META;
    let mut lat = Vec::with_capacity(WAKES as usize);
    for i in 0..WAKE_WARMUP + WAKES {
        let sid = (2 * i + 1) as u32;
        parked
            .write_all(&frame(FRAME_OPEN, inline, METHOD_PARK, sid, &[]))
            .expect("park");
        while state.long_polls.load(Ordering::Acquire) <= i {
            std::hint::spin_loop();
        }
        // Let the parked connection's thread go back to sleep in `poll`, as in a long poll.
        thread::sleep(Duration::from_micros(200));
        let t = Instant::now();
        waker
            .write_all(&frame(FRAME_OPEN, inline, METHOD_WAKE, sid, &[]))
            .expect("wake");
        let reply = read_frame(&mut parked);
        let took = t.elapsed();
        assert_eq!((reply.frame_type, reply.stream_id), (FRAME_DATA, sid));
        assert_eq!(read_frame(&mut waker).frame_type, FRAME_DATA);
        if i >= WAKE_WARMUP {
            lat.push(took);
        }
    }
    drop((parked, waker));
    stop(server, &state);
    lat.sort_unstable();
    (percentile_us(&lat, 0.50), percentile_us(&lat, 0.99))
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Alternating same-run pairs of the two experiment toggles against the committed behaviour.
fn main() {
    use rvisor_rpc::server::{EXPERIMENT_DIRECT_WRITE, EXPERIMENT_SKIP_WAKE};
    const PAIRS: usize = 12;
    println!("=== experiment: skip-wake during parse, direct write from the finishing thread ===");
    println!("{PAIRS} alternating pairs per case; p50 in us");
    for clients in [1, 16] {
        let (mut base, mut skip, mut wins) = (Vec::new(), Vec::new(), 0);
        for pair in 0..PAIRS {
            let mut p50 = [0.0; 2];
            for k in 0..2 {
                let on = (k + pair) % 2 == 1;
                EXPERIMENT_SKIP_WAKE.store(on, Ordering::Relaxed);
                p50[usize::from(on)] = run_burst(Mode::Hook, clients, false).p50_us;
            }
            EXPERIMENT_SKIP_WAKE.store(false, Ordering::Relaxed);
            println!(
                "burst {clients}c mem hook | wake = {:.1} | skip-wake = {:.1}",
                p50[0], p50[1]
            );
            wins += usize::from(p50[1] < p50[0]);
            base.push(p50[0]);
            skip.push(p50[1]);
        }
        println!(
            "burst {clients}c mem hook | skip-wake lower in {wins}/{PAIRS}; median wake = {:.1}, skip-wake = {:.1}; range wake = {:.1}-{:.1}, skip-wake = {:.1}-{:.1}",
            median(&mut base),
            median(&mut skip),
            base[0],
            base[PAIRS - 1],
            skip[0],
            skip[PAIRS - 1]
        );
    }
    let (mut queued, mut direct, mut wins) = (Vec::new(), Vec::new(), 0);
    for pair in 0..PAIRS {
        let mut p50 = [0.0; 2];
        for k in 0..2 {
            let on = (k + pair) % 2 == 1;
            EXPERIMENT_DIRECT_WRITE.store(on, Ordering::Relaxed);
            p50[usize::from(on)] = run_wake().0;
        }
        EXPERIMENT_DIRECT_WRITE.store(false, Ordering::Relaxed);
        println!(
            "wake 1 parked call | queued = {:.1} | direct = {:.1}",
            p50[0], p50[1]
        );
        wins += usize::from(p50[1] < p50[0]);
        queued.push(p50[0]);
        direct.push(p50[1]);
    }
    println!(
        "wake 1 parked call | direct lower in {wins}/{PAIRS}; median queued = {:.1}, direct = {:.1}; range queued = {:.1}-{:.1}, direct = {:.1}-{:.1}",
        median(&mut queued),
        median(&mut direct),
        queued[0],
        queued[PAIRS - 1],
        direct[0],
        direct[PAIRS - 1]
    );
}
