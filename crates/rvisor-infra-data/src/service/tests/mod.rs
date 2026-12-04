use super::*;
use crate::error::StatusCode;
use crate::proto::{FRAME_HEADER_LEN, RawFrameHeader, write_frame};
use crate::server::{BoundAddress, DataServer, DataServerHandle, ListenEndpoint};
use crate::{DataClient, DurabilityMode};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

pub(super) struct TempDir(pub(super) PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn fresh_dir(tag: &str) -> TempDir {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("rvisor-data-svc-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

struct Node {
    log: Arc<LocalWalDataLog>,
    srv: DataServerHandle,
    client: DataClient,
    counter: u64,
}

fn fixture_client(srv: &DataServerHandle) -> DataClient {
    let client = DataClient::connect(srv.bound_addr()).unwrap();
    let timeout = Some(Duration::from_secs(8));
    client.set_timeouts(timeout, timeout).unwrap();
    client
}

fn start(dir: &Path) -> Node {
    start_with(
        dir,
        DataServiceConfig::default(),
        Arc::new(SystemClock::new()),
    )
}

fn start_with(dir: &Path, cfg: DataServiceConfig, clock: Arc<dyn Clock>) -> Node {
    start_with_mode(dir, DurabilityMode::WalFdatasyncGroupCommit, cfg, clock)
}

fn start_with_mode(
    dir: &Path,
    mode: DurabilityMode,
    cfg: DataServiceConfig,
    clock: Arc<dyn Clock>,
) -> Node {
    let log = Arc::new(LocalWalDataLog::open(dir, mode).unwrap());
    let svc = DataService::open(
        cfg,
        Arc::clone(&log) as Arc<dyn DataLog>,
        Arc::new(MemoryStore::new()),
        clock,
    )
    .unwrap();
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(svc))
        .unwrap()
        .spawn();
    let mut client = fixture_client(&srv);
    let req = CreateOrOpenReq::named(ObjectKind::Counter, "sync", "c");
    let counter = client.create_or_open(&req).unwrap().object_id;
    Node {
        log,
        srv,
        client,
        counter,
    }
}

impl Node {
    fn counter(&mut self) -> i64 {
        self.client.counter_get(self.counter, false).unwrap()
    }

    fn counter_after_restart(self, dir: &Path) -> i64 {
        self.srv.shutdown();
        drop(self.log);
        let mut node = start(dir);
        let value = node.client.counter_get(self.counter, false).unwrap();
        node.srv.shutdown();
        value
    }

    /// Durable `CounterAdd`s pipelined in one write; returns each reply's status.
    fn pipelined_adds(&self, deltas: &[i64]) -> Vec<StatusCode> {
        self.pipelined_counter_adds(deltas.iter().map(|&delta| (self.counter, delta)))
            .into_iter()
            .map(|r| r.map_or_else(|e| e, |_| StatusCode::Ok))
            .collect()
    }

    fn pipelined_counter_adds(
        &self,
        adds: impl ExactSizeIterator<Item = (u64, i64)>,
    ) -> Vec<Result<i64, StatusCode>> {
        let frames = adds.map(|(object_id, delta)| {
            let mut payload = BinWriter::with_capacity(16);
            payload.write_u64(object_id);
            payload.write_i64(delta);
            (Opcode::CounterAdd, payload)
        });
        self.pipelined_frames(frames)
            .into_iter()
            .map(|r| r.map(|body| BinReader::new(&body).read_i64().unwrap()))
            .collect()
    }

    fn pipelined_frames(
        &self,
        frames: impl ExactSizeIterator<Item = (Opcode, BinWriter)>,
    ) -> Vec<Result<Vec<u8>, StatusCode>> {
        let BoundAddress::Tcp(addr) = self.srv.bound_addr() else {
            panic!("tcp listener");
        };
        let timeout = Duration::from_secs(8);
        let mut stream = TcpStream::connect_timeout(addr, timeout).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let count = frames.len();
        let mut wire = Vec::new();
        for (stream_id, (opcode, payload)) in (1..).zip(frames) {
            let hdr = FrameHeader::request(opcode, FLAG_DURABLE, stream_id, payload.len() as u32);
            write_frame(&mut wire, &hdr, payload.as_slice()).unwrap();
        }
        stream.write_all(&wire).unwrap();
        (0..count)
            .map(|_| {
                let mut raw = [0u8; FRAME_HEADER_LEN];
                stream.read_exact(&mut raw).unwrap();
                let hdr = RawFrameHeader::decode(&raw).validate(true).unwrap();
                let mut body = vec![0u8; hdr.payload_len as usize];
                stream.read_exact(&mut body).unwrap();
                if hdr.status == StatusCode::Ok {
                    Ok(body)
                } else {
                    Err(hdr.status)
                }
            })
            .collect()
    }
}

mod burst_schedules;
mod catalog_reaper;
mod grants_and_recovery;
mod snapshot;

pub(super) use grants_and_recovery::before_grant_counter_sample;

thread_local! {
    pub(super) static CHECK_SCAN_HOLDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
