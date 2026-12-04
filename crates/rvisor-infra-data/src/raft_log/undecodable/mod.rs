mod core;
mod dispatch_stop;

use std::time::Instant;

use rvisor_blob::MemoryStore;
use rvisor_infra_log::raft::{BoundRaftNode, ClusterConfig, RaftConfig, WalDurability};

use crate::service::DataServiceConfig;
use crate::util::ManualClock;
use crate::{BinWriter, Consistency, CreateOrOpenReq, ObjectKind, Opcode};

use super::*;

fn create_counter(min: Option<i64>, max: Option<i64>, consistency: Consistency) -> Vec<u8> {
    let mut req = CreateOrOpenReq::named(ObjectKind::Counter, "ns", "counter");
    req.min_val = min;
    req.max_val = max;
    req.consistency = consistency;
    create_record(1, req)
}

fn create_record(id: u64, req: CreateOrOpenReq) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u8(1);
    w.write_u64(id);
    req.encode(&mut w);
    w.write_u128(0);
    w.write_u128(0);
    w.into_vec()
}

fn counter_command(tag: u8, value: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u8(tag);
    w.write_u64(1);
    w.write_i64(value);
    w.into_vec()
}

fn counter(service: &DataService, flags: u16) -> Result<i64, DataError> {
    let mut out = BinWriter::new();
    service
        .dispatch_frame(
            Opcode::CounterGet,
            flags,
            1,
            1u64.to_le_bytes().to_vec(),
            &mut out,
        )
        .0?;
    Ok(i64::from_le_bytes(out.as_slice().try_into().unwrap()))
}

fn check_reason(message: &str, index: u64, reason: &str) {
    assert!(
        message.contains(&format!("index {index}:")) && message.contains(reason),
        "{message}"
    );
}

fn wait_for<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(result) = poll() {
            return result;
        }
        assert!(Instant::now() < deadline, "timed out waiting for Raft");
        std::thread::sleep(Duration::from_millis(10));
    }
}

type Node = Arc<RaftNode<DataRaftStateMachine>>;

fn nodes(count: usize, truncated: &[u8]) -> Vec<Node> {
    let bounds: Vec<_> = (0..count)
        .map(|_| BoundRaftNode::bind_ephemeral().unwrap())
        .collect();
    let voters = ClusterConfig::voters_only(
        bounds
            .iter()
            .enumerate()
            .map(|(i, b)| ((i + 1) as u64, b.addr))
            .collect(),
    );
    bounds
        .into_iter()
        .enumerate()
        .map(|(i, b)| {
            let cfg = RaftConfig::new(
                (i + 1) as u64,
                voters.clone(),
                WalDurability::InMemory,
                None,
            );
            let mut sm = DataRaftStateMachine::default();
            if i == 0 {
                sm = sm.with_truncate_record(truncated.to_vec());
            }
            Arc::new(RaftNode::spawn(cfg, sm, Some(b)).unwrap())
        })
        .collect()
}

fn service(log: Arc<RaftDataLog<RaftNode<DataRaftStateMachine>>>) -> DataService {
    DataService::with_raft_log(
        DataServiceConfig::default(),
        log,
        Arc::new(MemoryStore::new()),
        Arc::new(ManualClock::new(0)),
    )
    .unwrap()
}

fn propose_bad(node: &Node, payload: Vec<u8>) -> u64 {
    match node.propose(payload) {
        Ok(receipt) => receipt.index,
        Err(RaftError::StateMachineStopped(idx)) => idx,
        Err(other) => panic!("unexpected propose error: {other:?}"),
    }
}

fn create_kind(kind: ObjectKind, id: u64) -> Vec<u8> {
    create_record(id, CreateOrOpenReq::named(kind, "ns", "object"))
}

fn stops_at_second_record(kind: ObjectKind, record: &[u8], reason: &str) {
    let mut sm = DataRaftStateMachine::default();
    assert!(sm.apply(1, LeaderTerm(1), &create_kind(kind, 1)).is_empty());
    let response = sm.apply(2, LeaderTerm(2), record);
    assert_eq!(response.first(), Some(&1));
    check_reason(std::str::from_utf8(&response[1..]).unwrap(), 2, reason);
    assert_eq!(sm.apply(3, LeaderTerm(2), &[255]), response);
    assert_eq!(sm.last_applied_index(), 1);
    assert_eq!(sm.last_applied_term(), LeaderTerm(1));
}

fn serving_ring() -> (Node, Arc<DataService>) {
    let node = nodes(1, &[]).pop().unwrap();
    wait_for(|| (node.is_leader() && node.read_index().is_ok()).then_some(()));
    node.propose(create_kind(ObjectKind::Ring, 1)).unwrap();
    let svc = service(Arc::new(RaftDataLog::from_node(node.clone())));
    (node, Arc::new(svc))
}

struct HookBlobStore {
    inner: MemoryStore,
    on_get: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookBlobStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            on_get: Mutex::new(None),
        }
    }

    fn arm_on_get(&self, f: impl FnOnce() + Send + 'static) {
        *self.on_get.lock().unwrap() = Some(Box::new(f));
    }
}

impl rvisor_blob::BlobStore for HookBlobStore {
    fn put(
        &self,
        id: &rvisor_blob::BlobId,
        data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        let hook = self.on_get.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &rvisor_blob::BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(
        &self,
        id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &rvisor_blob::BlobId,
        expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}

struct HookClock {
    on_now: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl HookClock {
    fn new() -> Self {
        Self {
            on_now: Mutex::new(None),
        }
    }

    fn arm_on_now(&self, f: impl FnOnce() + Send + 'static) {
        *self.on_now.lock().unwrap() = Some(Box::new(f));
    }
}

impl crate::util::Clock for HookClock {
    fn now_unix_ms(&self) -> u64 {
        let hook = self.on_now.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        1000
    }
}

struct FailingPutBlobStore;

impl rvisor_blob::BlobStore for FailingPutBlobStore {
    fn put(
        &self,
        _id: &rvisor_blob::BlobId,
        _data: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected blob write failure",
        )))
    }

    fn get(&self, _id: &rvisor_blob::BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected blob read failure",
        )))
    }

    fn get_range(
        &self,
        _id: &rvisor_blob::BlobId,
        _offset: u64,
        _len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        Err(rvisor_blob::BlobError::Io(std::io::Error::other(
            "injected blob read failure",
        )))
    }

    fn head(
        &self,
        _id: &rvisor_blob::BlobId,
    ) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        Ok(None)
    }

    fn delete(
        &self,
        _id: &rvisor_blob::BlobId,
        _expected_version: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        Ok(false)
    }

    fn list(
        &self,
        _class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(rvisor_blob::BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        Ok(Vec::new())
    }
}
