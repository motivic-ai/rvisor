//! Regional quorum WAL replication (`ReplicateLogBatch`) and cross-region client pool
//! (`SyncDictDelta`, `SyncCounterDelta`, and `Global` home-region forwarding).

use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::error::{DataError, StatusCode};
use crate::log::DataLog;
use crate::proto::{
    BinReader, BinWriter, CounterDeltaSlot, DictDeltaEntry, FrameHeader, Opcode,
    ReplicateLogBatchResp, decode_error_payload, read_raw_frame, write_frame,
};

const PEER_IO_TIMEOUT: Duration = Duration::from_secs(5);
const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const PEER_RETRY_BACKOFF: Duration = Duration::from_millis(20);

/// Bidirectional stream transport used by replication & cross-region clients.
enum PeerTransport {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl PeerTransport {
    fn connect(addr: &str) -> Result<Self, DataError> {
        #[cfg(unix)]
        if let Some(path) = addr
            .strip_prefix("unix://")
            .or_else(|| addr.strip_prefix("unix:"))
        {
            let stream = UnixStream::connect(path)?;
            let _ = stream.set_read_timeout(Some(PEER_IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(PEER_IO_TIMEOUT));
            return Ok(Self::Unix(stream));
        }
        use std::net::ToSocketAddrs;
        let sock_addr = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| DataError::InvalidArgument(format!("cannot resolve peer '{addr}'")))?;
        let stream = TcpStream::connect_timeout(&sock_addr, PEER_CONNECT_TIMEOUT)?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(PEER_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(PEER_IO_TIMEOUT));
        Ok(Self::Tcp(stream))
    }

    fn try_clone(&self) -> Result<Self, DataError> {
        match self {
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
            #[cfg(unix)]
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
        }
    }
}

impl std::io::Read for PeerTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for PeerTransport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

/// Persistent `RVDT` connection with auto-reconnect for peer replication or cross-region RPCs.
struct PersistentRpcConn {
    addr: String,
    io: Option<(BufReader<PeerTransport>, BufWriter<PeerTransport>)>,
    next_stream_id: u64,
    read_buf: Vec<u8>,
}

impl PersistentRpcConn {
    fn new(addr: String) -> Self {
        Self {
            addr,
            io: None,
            next_stream_id: 1,
            read_buf: Vec::with_capacity(64 * 1024),
        }
    }

    fn disconnect(&mut self) {
        self.io = None;
    }

    fn ensure_connected(&mut self) -> Result<(), DataError> {
        if self.io.is_none() {
            let t = PeerTransport::connect(&self.addr)?;
            let r = t.try_clone()?;
            self.io = Some((
                BufReader::with_capacity(64 * 1024, r),
                BufWriter::with_capacity(64 * 1024, t),
            ));
        }
        Ok(())
    }

    fn call_raw(
        &mut self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        let mut last_err = None;
        for attempt in 0..2 {
            if let Err(e) = self.ensure_connected() {
                last_err = Some(e);
                self.disconnect();
                continue;
            }
            let sid = self.next_stream_id;
            self.next_stream_id += 1;
            let req_hdr = FrameHeader::request(opcode, flags, sid, payload.len() as u32);

            let (reader, writer) = self.io.as_mut().unwrap();
            let io_res = (|| -> Result<(FrameHeader, Vec<u8>), DataError> {
                write_frame(writer, &req_hdr, payload)?;
                writer.flush()?;
                let Some(raw) = read_raw_frame(reader, &mut self.read_buf)? else {
                    return Err(DataError::Io("peer closed connection".into()));
                };
                let hdr = raw.validate(true)?;
                if hdr.status != StatusCode::Ok {
                    return Err(decode_error_payload(hdr.status, &self.read_buf));
                }
                Ok((hdr, self.read_buf.clone()))
            })();

            match io_res {
                Ok(res) => return Ok(res),
                Err(DataError::Io(msg)) if attempt == 0 => {
                    last_err = Some(DataError::Io(msg));
                    self.disconnect();
                }
                Err(err) => {
                    if matches!(err, DataError::Io(_) | DataError::InvalidFrame(_)) {
                        self.disconnect();
                    }
                    return Err(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| DataError::Io("peer RPC failed".into())))
    }
}

struct QuorumState {
    target_index: u64,
    peer_match: Vec<u64>,
    stop: bool,
}

/// Regional majority-quorum WAL replicator pushing batches via `ReplicateLogBatch` (`0x0703`)
/// over persistent `TCP_NODELAY` connections.
pub struct QuorumReplicator {
    total_nodes: usize,
    quorum: usize,
    shared: Arc<(Mutex<QuorumState>, Condvar, Condvar)>,
    threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for QuorumReplicator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuorumReplicator")
            .field("total_nodes", &self.total_nodes)
            .field("quorum", &self.quorum)
            .finish()
    }
}

impl QuorumReplicator {
    /// Start background peer replication threads for `peers` backed by `log`.
    pub fn start(peers: Vec<String>, log: Arc<dyn DataLog>) -> Self {
        let total_nodes = 1 + peers.len();
        let quorum = (total_nodes / 2) + 1;
        let initial_idx = log.last_index();
        let shared = Arc::new((
            Mutex::new(QuorumState {
                target_index: initial_idx,
                peer_match: vec![0; peers.len()],
                stop: false,
            }),
            Condvar::new(), // notify_peers_cv
            Condvar::new(), // match_cv
        ));

        let mut threads = Vec::with_capacity(peers.len());
        for (peer_idx, addr) in peers.into_iter().enumerate() {
            let sh = Arc::clone(&shared);
            let log_clone = Arc::clone(&log);
            let handle = thread::Builder::new()
                .name(format!("rvisor-data-repl-{peer_idx}"))
                .spawn(move || {
                    run_peer_replicator(peer_idx, addr, log_clone, sh);
                })
                .expect("spawn regional replicator thread");
            threads.push(handle);
        }

        Self {
            total_nodes,
            quorum,
            shared,
            threads,
        }
    }

    pub fn total_nodes(&self) -> usize {
        self.total_nodes
    }

    pub fn quorum_size(&self) -> usize {
        self.quorum
    }

    /// Notify replication workers of `index` and block until a strict majority (`(N/2) + 1`,
    /// counting the leader itself) has durably persisted and acknowledged `index`.
    pub fn replicate_and_wait(&self, index: u64, timeout: Duration) -> Result<(), DataError> {
        if self.quorum <= 1 || index == 0 {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if index > st.target_index {
            st.target_index = index;
        }
        self.shared.1.notify_all();

        loop {
            let acked = 1 + st.peer_match.iter().filter(|&&m| m >= index).count();
            if acked >= self.quorum {
                return Ok(());
            }
            if st.stop {
                return Err(DataError::Draining(
                    "quorum replicator stopped before commit".into(),
                ));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(DataError::Timeout(format!(
                    "regional quorum not reached for log index {index} ({acked}/{} acks, need {})",
                    self.total_nodes, self.quorum
                )));
            }
            let (next_st, _) = self
                .shared
                .2
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = next_st;
        }
    }

    /// Signal all replication workers to stop.
    pub fn shutdown(&self) {
        let mut st = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        self.shared.1.notify_all();
        self.shared.2.notify_all();
    }
}

impl Drop for QuorumReplicator {
    fn drop(&mut self) {
        self.shutdown();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn run_peer_replicator(
    peer_idx: usize,
    addr: String,
    log: Arc<dyn DataLog>,
    shared: Arc<(Mutex<QuorumState>, Condvar, Condvar)>,
) {
    let mut conn = PersistentRpcConn::new(addr);
    let mut next_index = 1u64;
    let mut writer = BinWriter::with_capacity(64 * 1024);

    loop {
        let target = {
            let mut st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.stop {
                    return;
                }
                if st.target_index >= next_index {
                    break st.target_index;
                }
                let (next_st, _) = shared
                    .1
                    .wait_timeout(st, Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                st = next_st;
            }
        };

        let entries = match log.replay_from(next_index) {
            Ok(e) => e,
            Err(_) => {
                thread::sleep(PEER_RETRY_BACKOFF);
                continue;
            }
        };
        if entries.is_empty() {
            if log.last_index() < target {
                thread::sleep(Duration::from_millis(5));
            }
            continue;
        }

        let leader_term = log.leader_term().0;
        let prev_log_index = entries[0].index.saturating_sub(1);
        let commit_index = entries.last().map_or(prev_log_index, |e| e.index);

        writer.clear();
        writer.write_u64(leader_term);
        writer.write_u64(prev_log_index);
        writer.write_u64(commit_index);
        writer.write_u32(entries.len() as u32);
        for entry in &entries {
            writer.write_u64(entry.index);
            writer.write_u64(entry.term.0);
            writer.write_bytes(&entry.payload);
        }

        match conn.call_raw(Opcode::ReplicateLogBatch, 0, writer.as_slice()) {
            Ok((_hdr, resp_bytes)) => {
                if let Ok(resp) = decode_replicate_resp(&resp_bytes) {
                    if resp.success {
                        next_index = resp.match_index + 1;
                        let mut st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                        if resp.match_index > st.peer_match[peer_idx] {
                            st.peer_match[peer_idx] = resp.match_index;
                            shared.2.notify_all();
                        }
                    } else {
                        next_index = resp.match_index + 1;
                        if resp.current_term > leader_term {
                            let _ = log.advance_leader_term(rvisor_protocol::LeaderTerm(
                                resp.current_term,
                            ));
                        }
                    }
                } else {
                    conn.disconnect();
                    thread::sleep(PEER_RETRY_BACKOFF);
                }
            }
            Err(_) => {
                conn.disconnect();
                let st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                if st.stop {
                    return;
                }
                let _ = shared.1.wait_timeout(st, PEER_RETRY_BACKOFF);
            }
        }
    }
}

fn decode_replicate_resp(bytes: &[u8]) -> Result<ReplicateLogBatchResp, DataError> {
    let mut r = BinReader::new(bytes);
    let success = r.read_bool_u8("success")?;
    let match_index = r.read_u64()?;
    let current_term = r.read_u64()?;
    r.finish()?;
    Ok(ReplicateLogBatchResp {
        success,
        match_index,
        current_term,
    })
}

/// Pool of persistent `RVDT` connections to remote regional leaders for cross-region CRDT delta
/// synchronization and `Global` home-leader forwarding.
pub struct RemoteRegionPool {
    regions: HashMap<String, Arc<Mutex<PersistentRpcConn>>>,
}

impl std::fmt::Debug for RemoteRegionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRegionPool")
            .field("regions", &self.regions.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl RemoteRegionPool {
    pub fn new(remote_regions: HashMap<String, String>) -> Self {
        let mut regions = HashMap::with_capacity(remote_regions.len());
        for (name, addr) in remote_regions {
            regions.insert(name, Arc::new(Mutex::new(PersistentRpcConn::new(addr))));
        }
        Self { regions }
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    pub fn region_names(&self) -> Vec<String> {
        self.regions.keys().cloned().collect()
    }

    pub fn has_region(&self, name: &str) -> bool {
        self.regions.contains_key(name)
    }

    /// Forward an arbitrary `RVDT` request frame to `region_name`.
    pub fn forward_raw(
        &self,
        region_name: &str,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> Result<(FrameHeader, Vec<u8>), DataError> {
        let conn = self.regions.get(region_name).ok_or_else(|| {
            DataError::InvalidArgument(format!("unknown remote region '{region_name}'"))
        })?;
        let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.call_raw(opcode, flags, payload)
    }

    /// Push a batch of `Dict` LWW-Element-Map CRDT deltas to `region_name`.
    pub fn send_dict_delta(
        &self,
        region_name: &str,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        deltas: &[DictDeltaEntry],
    ) -> Result<u32, DataError> {
        let mut w = BinWriter::with_capacity(256 + deltas.len() * 64);
        w.write_str(namespace);
        w.write_str(name);
        w.write_u32(source_region_id);
        w.write_u32(deltas.len() as u32);
        for d in deltas {
            w.write_bytes(&d.key);
            w.write_u8(u8::from(d.deleted));
            w.write_u64(d.hlc_ms);
            w.write_u32(d.logical);
            w.write_u32(d.region_id);
            w.write_bytes(&d.value);
        }
        let (_hdr, resp) = self.forward_raw(region_name, Opcode::SyncDictDelta, 0, w.as_slice())?;
        let mut r = BinReader::new(&resp);
        let merged = r.read_u32()?;
        r.finish()?;
        Ok(merged)
    }

    /// Push PN-Counter CRDT slots to `region_name`.
    pub fn send_counter_delta(
        &self,
        region_name: &str,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        slots: &[CounterDeltaSlot],
    ) -> Result<i64, DataError> {
        let mut w = BinWriter::with_capacity(128 + slots.len() * 20);
        w.write_str(namespace);
        w.write_str(name);
        w.write_u32(source_region_id);
        w.write_u32(slots.len() as u32);
        for s in slots {
            w.write_u32(s.region_id);
            w.write_u64(s.pos);
            w.write_u64(s.neg);
        }
        let (_hdr, resp) =
            self.forward_raw(region_name, Opcode::SyncCounterDelta, 0, w.as_slice())?;
        let mut r = BinReader::new(&resp);
        let merged_value = r.read_i64()?;
        r.finish()?;
        Ok(merged_value)
    }
}
