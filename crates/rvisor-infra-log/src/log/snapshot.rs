use std::collections::{BTreeSet, HashMap};

use rvisor_protocol::{
    BlobId, ExitRecord, JobCreateRequest, JobId, LeaderTerm, PlacementEpoch, PlacementKind,
    PlacementRecord, RequestId,
};

use super::{
    CompactionStats, DedupEntry, JobEntry, JobState, JobTable, MANIFEST_OWNER_LEN,
    MIN_DEDUP_ENTRY_LEN, MIN_JOB_ENTRY_LEN, SNAPSHOT_HEADER_LEN, ShardLog,
    validate_exit_result_for,
};
use crate::error::LogError;
use crate::util::{FastBuildHasher, crc32};
use crate::wal::{SNAPSHOT_FORMAT_VERSION, SNAPSHOT_MAGIC};

impl ShardLog {
    pub(crate) fn prepare_compact_snapshot(
        &self,
        now_unix_ms: u64,
    ) -> Result<(Vec<u8>, LeaderTerm), LogError> {
        let snapshot_bytes = self.encode_snapshot_filtered(Some(now_unix_ms))?;
        Ok((snapshot_bytes, self.leader_term))
    }

    pub(crate) fn finish_compact(&mut self, now_unix_ms: u64) -> CompactionStats {
        let before = self.dedup.len();
        self.dedup
            .retain(|_, entry| now_unix_ms <= entry.deadline_unix_ms);
        let retained = self.dedup.len();

        CompactionStats {
            pruned_dedup_entries: before - retained,
            retained_dedup_entries: retained,
            job_count: self.jobs.len(),
            snapshot_log_index: self.log_index,
        }
    }

    /// Compact the shard log at timestamp `now_unix_ms`.
    ///
    /// Retains every `RequestId` dedup entry where `now_unix_ms <= deadline_unix_ms`,
    /// prunes expired entries (`now_unix_ms > deadline_unix_ms`), and — when file-backed —
    /// atomically writes a compacted snapshot and rotates the WAL.
    pub fn compact(&mut self, now_unix_ms: u64) -> Result<CompactionStats, LogError> {
        if self.wal.is_some() {
            let (snapshot_bytes, term) = self.prepare_compact_snapshot(now_unix_ms)?;
            if let Some(wal) = &mut self.wal {
                wal.write_snapshot_and_rotate(&snapshot_bytes, term)?;
            }
        }
        Ok(self.finish_compact(now_unix_ms))
    }

    /// Serialize the full shard state machine into a versioned, checksummed snapshot byte vector.
    pub fn encode_snapshot(&self) -> Result<Vec<u8>, LogError> {
        self.encode_snapshot_filtered(None)
    }

    /// Reconstruct an in-memory [`ShardLog`] from snapshot bytes produced by [`Self::encode_snapshot`].
    pub fn from_snapshot(bytes: &[u8]) -> Result<Self, LogError> {
        if bytes.len() < SNAPSHOT_HEADER_LEN {
            return Err(LogError::Corruption(format!(
                "snapshot truncated: {} bytes",
                bytes.len()
            )));
        }
        if bytes[0..4] != SNAPSHOT_MAGIC {
            return Err(LogError::Corruption(format!(
                "invalid snapshot magic: {:?}",
                &bytes[0..4]
            )));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if version != SNAPSHOT_FORMAT_VERSION {
            return Err(LogError::Corruption(format!(
                "unsupported snapshot format version: {version}"
            )));
        }
        if bytes[6..8] != [0, 0] || bytes[20..24] != [0, 0, 0, 0] {
            return Err(LogError::Corruption(
                "non-zero reserved bytes in snapshot header".into(),
            ));
        }
        let payload_len_u64 = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let payload_len = usize::try_from(payload_len_u64).map_err(|_| {
            LogError::Corruption(format!("snapshot payload_len overflow: {payload_len_u64}"))
        })?;
        let expected_crc = u32::from_le_bytes(bytes[16..20].try_into().unwrap());

        let expected_total = SNAPSHOT_HEADER_LEN
            .checked_add(payload_len)
            .ok_or_else(|| {
                LogError::Corruption(format!("snapshot total length overflow: {payload_len_u64}"))
            })?;
        if bytes.len() != expected_total {
            return Err(LogError::Corruption(format!(
                "snapshot payload length mismatch: expected {expected_total}, got {}",
                bytes.len()
            )));
        }

        let payload = &bytes[SNAPSHOT_HEADER_LEN..];
        let actual_crc = crc32(payload);
        if actual_crc != expected_crc {
            return Err(LogError::Corruption(format!(
                "snapshot CRC mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let mut cur = SnapCursor::new(payload);
        let shard_id = cur.get_u16()?;
        let reserved = cur.get_u16()?;
        if reserved != 0 {
            return Err(LogError::Corruption(
                "non-zero reserved bytes in snapshot metadata".into(),
            ));
        }
        let leader_term = LeaderTerm(cur.get_u64()?);
        let next_sequence = cur.get_u64()?;
        if next_sequence == 0 {
            return Err(LogError::Corruption(
                "snapshot next_sequence must be >= 1".into(),
            ));
        }
        let log_index = cur.get_u64()?;

        let dedup_count_u64 = cur.get_u64()?;
        let dedup_count = usize::try_from(dedup_count_u64).map_err(|_| {
            LogError::Corruption(format!("snapshot dedup_count overflow: {dedup_count_u64}"))
        })?;
        if dedup_count > cur.remaining() / MIN_DEDUP_ENTRY_LEN {
            return Err(LogError::Corruption(format!(
                "snapshot dedup_count {dedup_count} exceeds remaining {} bytes",
                cur.remaining()
            )));
        }
        let mut dedup =
            HashMap::with_capacity_and_hasher(dedup_count.min(65_536), FastBuildHasher::new());
        for _ in 0..dedup_count {
            let request_id = cur.get_array::<16>()?;
            let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
            let deadline_unix_ms = cur.get_u64()?;
            if job_id.shard != shard_id
                || job_id.sequence == 0
                || job_id.sequence == u64::MAX
                || next_sequence <= job_id.sequence
            {
                return Err(LogError::Corruption(format!(
                    "invalid dedup job_id {job_id} in snapshot for shard {shard_id} (next_sequence={next_sequence})"
                )));
            }
            if dedup
                .insert(
                    request_id,
                    DedupEntry {
                        job_id,
                        deadline_unix_ms,
                    },
                )
                .is_some()
            {
                return Err(LogError::Corruption(
                    "duplicate request_id in snapshot dedup table".into(),
                ));
            }
        }

        let job_count_u64 = cur.get_u64()?;
        let job_count = usize::try_from(job_count_u64).map_err(|_| {
            LogError::Corruption(format!("snapshot job_count overflow: {job_count_u64}"))
        })?;
        if job_count > cur.remaining() / MIN_JOB_ENTRY_LEN {
            return Err(LogError::Corruption(format!(
                "snapshot job_count {job_count} exceeds remaining {} bytes",
                cur.remaining()
            )));
        }
        let mut jobs = JobTable::new();
        let mut placements = HashMap::with_hasher(FastBuildHasher::new());
        let mut open_move_sequences = Vec::new();

        for _ in 0..job_count {
            let job_id = JobId::from_le_bytes(cur.get_array::<{ JobId::WIRE_LEN }>()?);
            if job_id.shard != shard_id || job_id.sequence == 0 || job_id.sequence == u64::MAX {
                return Err(LogError::Corruption(format!(
                    "invalid job_id {job_id} in snapshot for shard {shard_id}"
                )));
            }
            if next_sequence <= job_id.sequence {
                return Err(LogError::Corruption(format!(
                    "snapshot next_sequence ({next_sequence}) <= job sequence ({})",
                    job_id.sequence
                )));
            }
            if jobs.contains_key(&job_id.sequence) {
                return Err(LogError::Corruption(format!(
                    "duplicate job sequence {} in snapshot",
                    job_id.sequence
                )));
            }
            let state = JobState::from_u8(cur.get_u8()?)?;
            let flags = cur.get_u8()?;
            if flags & !0x1F != 0 {
                return Err(LogError::Corruption(
                    "unknown job flags bits in snapshot".into(),
                ));
            }
            let next_epoch = PlacementEpoch(cur.get_u64()?);
            if next_epoch.0 == 0 {
                return Err(LogError::Corruption(format!(
                    "snapshot job {job_id} next_epoch must be >= 1"
                )));
            }
            let exit_count = cur.get_u64()?;
            let total_exits = cur.get_u64()?;
            let incarnation = cur.get_u64()?;
            if incarnation == 0 {
                return Err(LogError::Corruption(format!(
                    "snapshot job {job_id} incarnation must be >= 1"
                )));
            }
            let created_log_index = cur.get_u64()?;
            let updated_log_index = cur.get_u64()?;

            let create_bytes = cur.get_array::<{ JobCreateRequest::WIRE_LEN }>()?;
            let create_request = JobCreateRequest::decode(&create_bytes)?;

            let current_placement = if flags & 0x01 != 0 {
                let p_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                let p = PlacementRecord::decode(&p_bytes)?;
                if p.kind != PlacementKind::Assigned || p.job_id != job_id || p.epoch >= next_epoch
                {
                    return Err(LogError::Corruption(format!(
                        "invalid current_placement in snapshot for job {job_id}: {p:?}"
                    )));
                }
                Some(p)
            } else {
                None
            };
            let open_move_intent = if flags & 0x02 != 0 {
                let m_bytes = cur.get_array::<{ PlacementRecord::WIRE_LEN }>()?;
                let m = PlacementRecord::decode(&m_bytes)?;
                if m.kind != PlacementKind::MoveIntent
                    || m.job_id != job_id
                    || m.epoch >= next_epoch
                {
                    return Err(LogError::Corruption(format!(
                        "invalid open_move_intent in snapshot for job {job_id}: {m:?}"
                    )));
                }
                Some(m)
            } else {
                None
            };
            let last_exit = if flags & 0x04 != 0 {
                let e_bytes = cur.get_array::<{ ExitRecord::WIRE_LEN }>()?;
                let e = ExitRecord::decode(&e_bytes)?;
                if e.job_id != job_id {
                    return Err(LogError::Corruption(format!(
                        "invalid last_exit in snapshot for job {job_id}: {e:?}"
                    )));
                }
                Some(e)
            } else {
                None
            };
            let (last_snapshot, last_snapshot_incarnation) = if flags & 0x08 != 0 {
                let digest = cur.get_array::<32>()?;
                if digest == [0u8; 32] {
                    return Err(LogError::Corruption(format!(
                        "invalid zero last_snapshot in snapshot for job {job_id}"
                    )));
                }
                let snap_inc = cur.get_u64()?;
                if snap_inc == 0 || snap_inc > incarnation {
                    return Err(LogError::Corruption(format!(
                        "invalid last_snapshot_incarnation {snap_inc} in snapshot for job {job_id} (incarnation={incarnation})"
                    )));
                }
                (Some(digest), snap_inc)
            } else {
                (None, 0)
            };
            let result = if flags & 0x10 != 0 {
                Some(BlobId::from_bytes(cur.get_array::<{ BlobId::WIRE_LEN }>()?))
            } else {
                None
            };

            match state {
                JobState::Pending => {
                    if current_placement.is_some()
                        || open_move_intent.is_some()
                        || last_exit.is_some()
                        || exit_count != 0
                        || result.is_some()
                    {
                        return Err(LogError::Corruption(
                            "pending job in snapshot has placement, move intent, exit, or result"
                                .into(),
                        ));
                    }
                }
                JobState::Placed | JobState::Running => {
                    if current_placement.is_none()
                        || last_exit.is_some()
                        || exit_count != 0
                        || result.is_some()
                    {
                        return Err(LogError::Corruption(
                            "placed/running job in snapshot missing placement or has exit or result"
                                .into(),
                        ));
                    }
                }
                JobState::Exited => {
                    let Some(exit) = last_exit else {
                        return Err(LogError::Corruption(
                            "exited job in snapshot has invalid placement/exit state".into(),
                        ));
                    };
                    if current_placement.is_some() || open_move_intent.is_some() || exit_count != 1
                    {
                        return Err(LogError::Corruption(
                            "exited job in snapshot has invalid placement/exit state".into(),
                        ));
                    }
                    if let Err(err) =
                        validate_exit_result_for(create_request.kind, exit.reason, result)
                    {
                        return Err(LogError::Corruption(format!(
                            "invalid result blob in snapshot for job {job_id}: {err}"
                        )));
                    }
                }
            }

            if let Some(p) = current_placement {
                placements.insert(job_id.sequence, p);
            }
            if open_move_intent.is_some() {
                open_move_sequences.push(job_id.sequence);
            }

            jobs.insert(
                job_id.sequence,
                JobEntry {
                    job_id,
                    create_request,
                    state,
                    current_placement,
                    open_move_intent,
                    next_epoch,
                    last_exit,
                    exit_count,
                    total_exits,
                    incarnation,
                    created_log_index,
                    updated_log_index,
                    last_snapshot,
                    last_snapshot_incarnation,
                    result,
                },
            );
        }

        // Trailing sections, written only when non-empty so older snapshots stay readable.
        let mut manifest_owners = BTreeSet::new();
        let mut groups = super::JobGroupRegistry::new();
        let mut snapshot_vivid_views = std::collections::BTreeMap::new();
        if cur.remaining() != 0 {
            let count = cur.get_u64()?;
            let owners_bytes = (count as usize)
                .checked_mul(MANIFEST_OWNER_LEN)
                .ok_or_else(|| {
                    LogError::Corruption("snapshot manifest owner count overflow".into())
                })?;
            if owners_bytes > cur.remaining() {
                return Err(LogError::Corruption(format!(
                    "snapshot manifest owner count {count} exceeds remaining {} bytes",
                    cur.remaining()
                )));
            }
            for _ in 0..count {
                let owner = (cur.get_u64()?, cur.get_array::<32>()?);
                if manifest_owners.last().is_some_and(|last| *last >= owner) {
                    return Err(LogError::Corruption(
                        "snapshot manifest owners are not strictly ascending".into(),
                    ));
                }
                manifest_owners.insert(owner);
            }
            if cur.remaining() != 0 {
                let group_count = cur.get_u64()?;
                let mut prev_group_id: Option<u64> = None;
                for _ in 0..group_count {
                    let created_unix_ms = cur.get_u64()?;
                    let updated_unix_ms = cur.get_u64()?;
                    let spec_len = usize::from(cur.get_u16()?);
                    let spec_bytes = cur.get_slice(spec_len)?;
                    let spec = rvisor_protocol::JobGroupSpec::decode(spec_bytes)?;
                    if prev_group_id.is_some_and(|prev| prev >= spec.group_id) {
                        return Err(LogError::Corruption(
                            "snapshot job groups are not strictly ascending".into(),
                        ));
                    }
                    prev_group_id = Some(spec.group_id);
                    let member_count = usize::from(cur.get_u16()?);
                    let mut member_job_ids = Vec::with_capacity(member_count);
                    for _ in 0..member_count {
                        let job_id = JobId::from_le_bytes(cur.get_array::<10>()?);
                        if job_id.shard != shard_id || !jobs.contains_key(&job_id.sequence) {
                            return Err(LogError::Corruption(format!(
                                "snapshot job group {} references unknown job {job_id:?}",
                                spec.group_id
                            )));
                        }
                        member_job_ids.push(job_id);
                    }
                    groups
                        .register_group_at(spec, member_job_ids, created_unix_ms, updated_unix_ms)
                        .map_err(|err| {
                            LogError::Corruption(format!("snapshot job group invalid: {err}"))
                        })?;
                }
                if cur.remaining() != 0 {
                    let vivid_count = cur.get_u64()?;
                    if vivid_count == 0 {
                        return Err(LogError::Corruption(
                            "snapshot has empty trailing snapshot_vivid_views section".into(),
                        ));
                    }
                    let mut prev_manifest: Option<rvisor_protocol::Digest> = None;
                    for _ in 0..vivid_count {
                        let manifest = cur.get_array::<32>()?;
                        if manifest == [0u8; 32] {
                            return Err(LogError::Corruption(
                                "snapshot vivid view has zero manifest digest".into(),
                            ));
                        }
                        if prev_manifest.is_some_and(|prev| prev >= manifest) {
                            return Err(LogError::Corruption(
                                "snapshot vivid views are not strictly ascending".into(),
                            ));
                        }
                        prev_manifest = Some(manifest);
                        let machine_view_digest = cur.get_array::<32>()?;
                        let tag_len = usize::from(cur.get_u8()?);
                        let cpu_tag = if tag_len == 0 {
                            None
                        } else {
                            let tag_bytes = cur.get_slice(tag_len)?;
                            let s = std::str::from_utf8(tag_bytes).map_err(|err| {
                                LogError::Corruption(format!(
                                    "snapshot vivid cpu_tag invalid UTF-8: {err}"
                                ))
                            })?;
                            rvisor_protocol::validate_vivid_cpu_tag(s)?;
                            Some(s.to_owned())
                        };
                        snapshot_vivid_views.insert(
                            manifest,
                            super::VividSnapshotView {
                                cpu_tag,
                                machine_view_digest,
                            },
                        );
                    }
                } else if group_count == 0 {
                    return Err(LogError::Corruption(
                        "snapshot has empty trailing job_groups section".into(),
                    ));
                }
            } else if count == 0 {
                return Err(LogError::Corruption(
                    "snapshot has empty trailing manifest_owners section".into(),
                ));
            }
        }
        if cur.remaining() != 0 {
            return Err(LogError::Corruption(format!(
                "snapshot has {} trailing bytes",
                cur.remaining()
            )));
        }

        Ok(Self {
            shard_id,
            leader_term,
            next_sequence,
            log_index,
            dedup,
            placements,
            open_move_sequences,
            jobs,
            manifest_owners,
            groups,
            snapshot_vivid_views,
            wal: None,
        })
    }

    fn encode_snapshot_filtered(&self, prune_at_unix_ms: Option<u64>) -> Result<Vec<u8>, LogError> {
        let mut dedup_entries: Vec<(RequestId, DedupEntry)> = self
            .dedup
            .iter()
            .filter(|(_, entry)| match prune_at_unix_ms {
                Some(now) => now <= entry.deadline_unix_ms,
                None => true,
            })
            .map(|(&k, &v)| (k, v))
            .collect();
        dedup_entries.sort_unstable_by_key(|(req_id, _)| *req_id);

        let mut job_entries: Vec<&JobEntry> = self.jobs.values().collect();
        job_entries.sort_unstable_by_key(|e| e.job_id);

        let estimated_payload = 44 + dedup_entries.len() * 34 + job_entries.len() * 384;
        let mut out = Vec::with_capacity(SNAPSHOT_HEADER_LEN + estimated_payload);
        out.resize(SNAPSHOT_HEADER_LEN, 0);

        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.leader_term.0.to_le_bytes());
        out.extend_from_slice(&self.next_sequence.to_le_bytes());
        out.extend_from_slice(&self.log_index.to_le_bytes());

        out.extend_from_slice(&(dedup_entries.len() as u64).to_le_bytes());
        for (req_id, entry) in &dedup_entries {
            out.extend_from_slice(req_id);
            out.extend_from_slice(&entry.job_id.to_le_bytes());
            out.extend_from_slice(&entry.deadline_unix_ms.to_le_bytes());
        }

        out.extend_from_slice(&(job_entries.len() as u64).to_le_bytes());
        for entry in &job_entries {
            out.extend_from_slice(&entry.job_id.to_le_bytes());
            out.push(entry.state as u8);
            let mut flags = 0u8;
            if entry.current_placement.is_some() {
                flags |= 0x01;
            }
            if entry.open_move_intent.is_some() {
                flags |= 0x02;
            }
            if entry.last_exit.is_some() {
                flags |= 0x04;
            }
            if entry.last_snapshot.is_some() {
                flags |= 0x08;
            }
            if entry.result.is_some() {
                flags |= 0x10;
            }
            out.push(flags);
            out.extend_from_slice(&entry.next_epoch.0.to_le_bytes());
            out.extend_from_slice(&entry.exit_count.to_le_bytes());
            out.extend_from_slice(&entry.total_exits.to_le_bytes());
            out.extend_from_slice(&entry.incarnation.to_le_bytes());
            out.extend_from_slice(&entry.created_log_index.to_le_bytes());
            out.extend_from_slice(&entry.updated_log_index.to_le_bytes());
            out.extend_from_slice(&entry.create_request.encode()?);
            if let Some(p) = &entry.current_placement {
                out.extend_from_slice(&p.encode()?);
            }
            if let Some(m) = &entry.open_move_intent {
                out.extend_from_slice(&m.encode()?);
            }
            if let Some(e) = &entry.last_exit {
                out.extend_from_slice(&e.encode()?);
            }
            if let Some(snap) = &entry.last_snapshot {
                out.extend_from_slice(snap);
                out.extend_from_slice(&entry.last_snapshot_incarnation.to_le_bytes());
            }
            if let Some(result) = &entry.result {
                out.extend_from_slice(&result.to_bytes());
            }
        }

        if !self.manifest_owners.is_empty()
            || !self.groups.is_empty()
            || !self.snapshot_vivid_views.is_empty()
        {
            out.extend_from_slice(&(self.manifest_owners.len() as u64).to_le_bytes());
            for (tenant_id, manifest) in &self.manifest_owners {
                out.extend_from_slice(&tenant_id.to_le_bytes());
                out.extend_from_slice(manifest);
            }
        }
        if !self.groups.is_empty() || !self.snapshot_vivid_views.is_empty() {
            let sorted = self.groups.sorted_groups();
            out.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
            for reg in sorted {
                let spec_bytes = reg.spec.encode()?;
                let spec_len = u16::try_from(spec_bytes.len()).map_err(|_| {
                    LogError::Corruption("snapshot job group spec exceeds u16 length".into())
                })?;
                let member_count = u16::try_from(reg.member_job_ids.len()).map_err(|_| {
                    LogError::Corruption("snapshot job group members exceed u16".into())
                })?;
                out.extend_from_slice(&reg.created_unix_ms.to_le_bytes());
                out.extend_from_slice(&reg.updated_unix_ms.to_le_bytes());
                out.extend_from_slice(&spec_len.to_le_bytes());
                out.extend_from_slice(&spec_bytes);
                out.extend_from_slice(&member_count.to_le_bytes());
                for job_id in &reg.member_job_ids {
                    out.extend_from_slice(&job_id.to_le_bytes());
                }
            }
        }
        if !self.snapshot_vivid_views.is_empty() {
            out.extend_from_slice(&(self.snapshot_vivid_views.len() as u64).to_le_bytes());
            for (manifest, view) in &self.snapshot_vivid_views {
                let tag_bytes: &[u8] = match &view.cpu_tag {
                    Some(tag) => {
                        rvisor_protocol::validate_vivid_cpu_tag(tag)?;
                        tag.as_bytes()
                    }
                    None => &[],
                };
                let tag_len = u8::try_from(tag_bytes.len()).map_err(|_| {
                    LogError::Corruption("snapshot vivid cpu_tag length exceeds u8".into())
                })?;
                out.extend_from_slice(manifest);
                out.extend_from_slice(&view.machine_view_digest);
                out.push(tag_len);
                out.extend_from_slice(tag_bytes);
            }
        }

        let payload_len = (out.len() - SNAPSHOT_HEADER_LEN) as u64;
        let checksum = crc32(&out[SNAPSHOT_HEADER_LEN..]);
        out[0..4].copy_from_slice(&SNAPSHOT_MAGIC);
        out[4..6].copy_from_slice(&SNAPSHOT_FORMAT_VERSION.to_le_bytes());
        // out[6..8] reserved zero
        out[8..16].copy_from_slice(&payload_len.to_le_bytes());
        out[16..20].copy_from_slice(&checksum.to_le_bytes());
        // out[20..24] reserved zero
        Ok(out)
    }
}

struct SnapCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SnapCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn get_slice(&mut self, len: usize) -> Result<&'a [u8], LogError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| LogError::Corruption("snapshot offset overflow".into()))?;
        if end > self.buf.len() {
            return Err(LogError::Corruption(format!(
                "snapshot truncated: needed {end} bytes, have {}",
                self.buf.len()
            )));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn get_array<const N: usize>(&mut self) -> Result<[u8; N], LogError> {
        Ok(self.get_slice(N)?.try_into().unwrap())
    }

    fn get_u8(&mut self) -> Result<u8, LogError> {
        Ok(self.get_array::<1>()?[0])
    }

    fn get_u16(&mut self) -> Result<u16, LogError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    fn get_u64(&mut self) -> Result<u64, LogError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }
}
