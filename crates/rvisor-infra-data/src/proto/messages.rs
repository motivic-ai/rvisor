use std::time::Duration;

use crate::error::DataError;

use super::{BinReader, BinWriter, Consistency, ObjectKind};

// ---------------------------------------------------------------------------
// Wire Request & Response Structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelloReq {
    pub min_ver: u16,
    pub max_ver: u16,
    pub client_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelloResp {
    pub negotiated_ver: u16,
    pub region_id: u32,
    pub region_name: String,
    pub server_id: u64,
    pub max_frame_bytes: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateOrOpenReq {
    pub kind: ObjectKind,
    pub namespace: String,
    pub name: String,
    pub session_id: u64,
    pub consistency: Consistency,
    pub durable_default: bool,
    pub capacity: u64,
    pub max_bytes: u64,
    pub ttl_ms: u64,
    pub obj_flags: u32,
    pub min_val: Option<i64>,
    pub max_val: Option<i64>,
    pub home_region: String,
}

impl CreateOrOpenReq {
    pub fn named(kind: ObjectKind, namespace: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind,
            namespace: namespace.into(),
            name: name.into(),
            session_id: 0,
            consistency: Consistency::Regional,
            durable_default: false,
            capacity: 0,
            max_bytes: 0,
            ttl_ms: 0,
            obj_flags: 0,
            min_val: None,
            max_val: None,
            home_region: String::new(),
        }
    }

    pub fn ephemeral(kind: ObjectKind, namespace: impl Into<String>, session_id: u64) -> Self {
        Self {
            kind,
            namespace: namespace.into(),
            name: String::new(),
            session_id,
            consistency: Consistency::Regional,
            durable_default: false,
            capacity: 0,
            max_bytes: 0,
            ttl_ms: 0,
            obj_flags: 0,
            min_val: None,
            max_val: None,
            home_region: String::new(),
        }
    }

    pub fn encoded_len(&self) -> usize {
        53usize
            .saturating_add(self.namespace.len())
            .saturating_add(self.name.len())
            .saturating_add(self.home_region.len())
            .saturating_add(if self.min_val.is_some() { 8 } else { 0 })
            .saturating_add(if self.max_val.is_some() { 8 } else { 0 })
    }

    pub fn encode(&self, w: &mut BinWriter) {
        w.write_u8(self.kind as u8);
        w.write_str(&self.namespace);
        w.write_str(&self.name);
        w.write_u64(self.session_id);
        w.write_u8(self.consistency as u8);
        w.write_u8(u8::from(self.durable_default));
        w.write_u64(self.capacity);
        w.write_u64(self.max_bytes);
        w.write_u64(self.ttl_ms);
        w.write_u32(self.obj_flags);
        w.write_opt_i64(self.min_val);
        w.write_opt_i64(self.max_val);
        w.write_str(&self.home_region);
    }

    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let kind_raw = r.read_u8()?;
        let kind = ObjectKind::from_u8(kind_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown object kind {kind_raw}")))?;
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let session_id = r.read_u64()?;
        let cons_raw = r.read_u8()?;
        let consistency = Consistency::from_u8(cons_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown consistency {cons_raw}")))?;
        let durable_default = r.read_bool_u8("durable_default")?;
        let capacity = r.read_u64()?;
        let max_bytes = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        let obj_flags = r.read_u32()?;
        let min_val = r.read_opt_i64()?;
        let max_val = r.read_opt_i64()?;
        let home_region = r.read_string()?;
        Ok(Self {
            kind,
            namespace,
            name,
            session_id,
            consistency,
            durable_default,
            capacity,
            max_bytes,
            ttl_ms,
            obj_flags,
            min_val,
            max_val,
            home_region,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateOrOpenResp {
    pub object_id: u64,
    pub created: bool,
    pub kind: ObjectKind,
    pub consistency: Consistency,
    pub read_token: u128,
    pub write_token: u128,
}

impl CreateOrOpenResp {
    pub fn encode(&self, w: &mut BinWriter) {
        w.write_u64(self.object_id);
        w.write_u8(u8::from(self.created));
        w.write_u8(self.kind as u8);
        w.write_u8(self.consistency as u8);
        w.write_u128(self.read_token);
        w.write_u128(self.write_token);
    }

    pub fn decode(r: &mut BinReader<'_>) -> Result<Self, DataError> {
        let object_id = r.read_u64()?;
        let created = r.read_bool_u8("created")?;
        let kind_raw = r.read_u8()?;
        let kind = ObjectKind::from_u8(kind_raw)
            .ok_or_else(|| DataError::InvalidFrame(format!("unknown object kind {kind_raw}")))?;
        let cons_raw = r.read_u8()?;
        let consistency = Consistency::from_u8(cons_raw)
            .ok_or_else(|| DataError::InvalidFrame(format!("unknown consistency {cons_raw}")))?;
        let read_token = r.read_u128()?;
        let write_token = r.read_u128()?;
        Ok(Self {
            object_id,
            created,
            kind,
            consistency,
            read_token,
            write_token,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectSummary {
    pub object_id: u64,
    pub kind: ObjectKind,
    pub ephemeral: bool,
    pub consistency: Consistency,
    pub namespace: String,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectScanEntry {
    pub object_id: u64,
    pub kind: ObjectKind,
    pub consistency: Consistency,
    pub name: String,
    pub count: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObjectScanResp {
    pub done: bool,
    pub cursor: String,
    pub entries: Vec<ObjectScanEntry>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingAppendResp {
    pub first_seq: u64,
    pub last_seq: u64,
    pub tail_seq: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingFetchItem {
    pub seq: u64,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RingFetchResp {
    pub next_seq: u64,
    pub tail_seq: u64,
    pub items: Vec<RingFetchItem>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingSeekResp {
    pub new_cursor: u64,
    pub earliest_seq: u64,
    pub tail_seq: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RingStatsResp {
    pub earliest_seq: u64,
    pub tail_seq: u64,
    pub len: u64,
    pub total_bytes: u64,
    pub capacity: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueuePutResp {
    pub first_seq: u64,
    pub last_seq: u64,
    pub backlog: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueDelivery {
    pub delivery_id: u64,
    pub seq: u64,
    pub attempts: u32,
    pub payload: Vec<u8>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueueStatsResp {
    pub queued: u64,
    pub in_flight: u64,
    pub total_enqueued: u64,
    pub total_acked: u64,
    pub total_redelivered: u64,
    pub single_reader: bool,
    /// How long the oldest queued message has waited; `None` when nothing is queued.
    pub oldest_queued_age: Option<Duration>,
    /// Cumulative count of messages dropped because their maximum wait ran out.
    pub total_expired: u64,
}

/// Message visibility state reported by `QueuePeek`.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum QueuePeekState {
    Waiting = 1,
    InFlight = 2,
}

impl QueuePeekState {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Waiting),
            2 => Some(Self::InFlight),
            _ => None,
        }
    }
}

/// One message entry returned by `QueuePeek`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuePeekEntry {
    pub seq: u64,
    pub state: QueuePeekState,
    pub attempts: u32,
    pub age_ms: Option<u64>,
    pub expire_at_ms: u64,
    pub visible_at_ms: u64,
    pub consumer_id: String,
    pub body_len: u64,
    pub preview: Vec<u8>,
}

/// One page returned by `QueuePeek`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuePeekResp {
    pub done: bool,
    pub queued: u64,
    pub in_flight: u64,
    pub entries: Vec<QueuePeekEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictGetItem {
    pub version: u64,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictCasResp {
    pub swapped: bool,
    pub version: u64,
    pub current: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictKeysResp {
    pub next_cursor: u64,
    pub done: bool,
    pub total_len: u64,
    pub keys: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictScanEntry {
    pub key: Vec<u8>,
    pub version: u64,
    pub value_len: u64,
    pub preview: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictScanResp {
    pub done: bool,
    pub dict_version: u64,
    pub live_len: u64,
    pub entries: Vec<DictScanEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictChangeEntry {
    pub key: Vec<u8>,
    pub version: u64,
    pub deleted: bool,
    pub value: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictChangesResp {
    pub epoch: u64,
    pub current_version: u64,
    pub reset_required: bool,
    pub done: bool,
    pub entries: Vec<DictChangeEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DictTxWrite {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CounterCasResp {
    pub swapped: bool,
    pub current_value: i64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockAcquireResp {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
    pub reentrant_depth: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockRenewResp {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockCheckResp {
    pub fencing_token: u64,
    pub expires_at_ms: u64,
    pub reentrant_depth: u32,
    pub recall_pending: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FutureAwaitResp {
    pub resolved: bool,
    pub is_error: bool,
    pub error_code: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FutureSubscribeResp {
    pub delivered: bool,
    pub delivery_id: u64,
    pub is_error: bool,
    pub error_code: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DictDeltaEntry {
    pub key: Vec<u8>,
    pub deleted: bool,
    pub hlc_ms: u64,
    pub logical: u32,
    pub region_id: u32,
    pub value: Vec<u8>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CounterDeltaSlot {
    pub region_id: u32,
    pub pos: u64,
    pub neg: u64,
}
