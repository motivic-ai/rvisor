//! Shared little-endian binary encoding/decoding helpers used by Raft commands,
//! snapshots, and the `"RVMB"` TCP RPC wire protocol.

use rvisor_protocol::{
    GpuClass, GpuSlotClass, HostArch, HostCapabilities, HostProbe, JoinRequest, JoinResponse,
    LeaseTerm, MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES, WireError, WorkerId,
};

use crate::error::{RpcErrorCode, RpcErrorInfo};
use crate::types::{
    DepartureReason, GroupId, GroupKind, Locality, MAX_GROUP_REPLICAS, MembershipEvent,
    RegionState, RegionStatusEvent, RegionStatusRecord, ReplicaEndpoint, ReplicaRole, WorkerRecord,
    WorkerStatus,
};

/// Upper bound on upfront `Vec::with_capacity` when decoding untrusted counts.
pub(crate) const MAX_INITIAL_VEC_CAP: usize = 4096;

pub(crate) fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_str(out: &mut Vec<u8>, s: &str, field: &'static str) -> Result<(), WireError> {
    let len = u16::try_from(s.len()).map_err(|_| WireError::InvalidField(field))?;
    put_u16(out, len);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

pub(crate) fn put_opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
    match v {
        None => out.push(0),
        Some(x) => {
            out.push(1);
            put_u64(out, x);
        }
    }
}

/// Encode an optional trailing [`LeaseTerm`] fence while keeping `None` byte-identical
/// to legacy payloads lacking the optional trailing tag.
pub(crate) fn put_trailing_opt_lease_term(out: &mut Vec<u8>, v: Option<LeaseTerm>) {
    if let Some(lt) = v {
        put_opt_u64(out, Some(lt.0));
    }
}

pub(crate) fn put_host_probe(out: &mut Vec<u8>, probe: &HostProbe) {
    out.push(probe.arch as u8);
    out.extend_from_slice(&probe.cpu_feature_fingerprint);
    put_u32(out, probe.total_memory_mib);
    put_u32(out, probe.total_cpu_millis);
    out.push(probe.capabilities().to_byte());
    out.push(u8::from(probe.reclaimable));
    put_u32(out, probe.reclaim_notice_ms);
    put_u16(out, probe.gpu_count);
    put_u16(out, probe.kernel_major);
    put_u16(out, probe.kernel_minor);
    put_u32(out, probe.page_size_bytes);
    out.push(probe.user_va_bits);
    out.extend_from_slice(&probe.warden_build_digest);
}

pub(crate) fn validate_gpu_classes(classes: &[GpuSlotClass]) -> Result<(), WireError> {
    if classes.len() > MAX_GPU_SLOT_CLASSES {
        return Err(WireError::InvalidField("host_probe.gpu_classes"));
    }
    for (idx, slot) in classes.iter().enumerate() {
        if slot.count == 0 {
            return Err(WireError::InvalidField("gpu_slot_class.count"));
        }
        if slot.model.len() > MAX_GPU_CLASS_STRING_LEN {
            return Err(WireError::InvalidField("gpu_slot_class.model"));
        }
        if slot.class.driver_version.len() > MAX_GPU_CLASS_STRING_LEN {
            return Err(WireError::InvalidField("gpu_class.driver_version"));
        }
        if slot.class.mig_profile.len() > MAX_GPU_CLASS_STRING_LEN {
            return Err(WireError::InvalidField("gpu_class.mig_profile"));
        }
        if idx > 0 && classes[idx - 1].class >= slot.class {
            return Err(WireError::InvalidField("host_probe.gpu_classes.order"));
        }
    }
    Ok(())
}

pub(crate) fn put_gpu_classes(
    out: &mut Vec<u8>,
    classes: &[GpuSlotClass],
) -> Result<(), WireError> {
    validate_gpu_classes(classes)?;
    put_u16(out, classes.len() as u16);
    for slot in classes {
        put_u16(out, slot.count);
        put_u16(out, slot.class.pci_vendor_id);
        put_u16(out, slot.class.pci_device_id);
        put_u32(out, slot.class.memory_mib);
        put_str(out, &slot.model, "gpu_slot_class.model")?;
        put_str(out, &slot.class.driver_version, "gpu_class.driver_version")?;
        put_str(out, &slot.class.mig_profile, "gpu_class.mig_profile")?;
    }
    Ok(())
}

/// Encode `classes` as a backward-compatible trailing section, emitting nothing when empty
/// so legacy v1 payloads remain byte-identical.
pub(crate) fn put_trailing_gpu_classes(
    out: &mut Vec<u8>,
    classes: &[GpuSlotClass],
) -> Result<(), WireError> {
    if !classes.is_empty() {
        put_gpu_classes(out, classes)?;
    }
    Ok(())
}

/// Encode a backward-compatible trailing table of `(worker_id, gpu_classes)` entries for
/// every worker whose `probe.gpu_classes` is non-empty. Emits nothing if none have classes.
pub(crate) fn put_worker_gpu_classes_table<'a>(
    out: &mut Vec<u8>,
    workers: impl IntoIterator<Item = &'a WorkerRecord>,
) -> Result<(), WireError> {
    let entries: Vec<(WorkerId, &[GpuSlotClass])> = workers
        .into_iter()
        .filter(|w| !w.probe.gpu_classes.is_empty())
        .map(|w| (w.worker_id, w.probe.gpu_classes.as_slice()))
        .collect();
    if entries.is_empty() {
        return Ok(());
    }
    let count = u32::try_from(entries.len())
        .map_err(|_| WireError::InvalidField("worker_gpu_classes.count"))?;
    put_u32(out, count);
    for (wid, classes) in entries {
        put_u64(out, wid);
        put_gpu_classes(out, classes)?;
    }
    Ok(())
}

pub(crate) fn put_join_request(out: &mut Vec<u8>, req: &JoinRequest) -> Result<(), WireError> {
    put_u16(out, req.min_protocol_version);
    put_u16(out, req.max_protocol_version);
    put_str(out, &req.identity, "join_request.identity")?;
    put_str(out, &req.listen_addr, "join_request.listen_addr")?;
    put_str(out, &req.tunnel_addr, "join_request.tunnel_addr")?;
    put_host_probe(out, &req.probe);
    Ok(())
}

pub(crate) fn put_join_response(out: &mut Vec<u8>, resp: &JoinResponse) {
    put_u16(out, resp.negotiated_protocol_version);
    put_u64(out, resp.worker_id);
    put_u64(out, resp.lease_term.0);
    put_u64(out, resp.lease_duration_ms);
    put_u64(out, resp.fence_margin_ms);
    out.extend_from_slice(&resp.tunnel_key);
    put_u32(out, resp.telemetry_interval_ms);
}

pub(crate) fn put_locality(out: &mut Vec<u8>, loc: &Locality) -> Result<(), WireError> {
    put_str(out, &loc.region_id, "locality.region_id")?;
    put_str(out, &loc.az_id, "locality.az_id")?;
    put_str(out, &loc.vpc_id, "locality.vpc_id")?;
    Ok(())
}

pub(crate) fn put_worker_status(out: &mut Vec<u8>, status: WorkerStatus) {
    match status {
        WorkerStatus::Active => {
            out.push(0);
        }
        WorkerStatus::Draining { drain_until_ms } => {
            out.push(1);
            put_u64(out, drain_until_ms);
        }
        WorkerStatus::Departed { reason } => {
            out.push(2);
            out.push(reason as u8);
        }
        WorkerStatus::Cordoned => {
            out.push(3);
        }
    }
}

pub(crate) fn put_worker_record(out: &mut Vec<u8>, rec: &WorkerRecord) -> Result<(), WireError> {
    put_u64(out, rec.worker_id);
    put_str(out, &rec.identity, "worker_record.identity")?;
    put_str(out, &rec.listen_addr, "worker_record.listen_addr")?;
    put_str(out, &rec.tunnel_addr, "worker_record.tunnel_addr")?;
    put_host_probe(out, &rec.probe);
    put_locality(out, &rec.locality)?;
    put_u64(out, rec.lease_term.0);
    put_u64(out, rec.lease_renewal_seq);
    put_u64(out, rec.lease_duration_ms);
    put_u64(out, rec.fence_margin_ms);
    out.extend_from_slice(&rec.tunnel_key);
    put_u32(out, rec.telemetry_interval_ms);
    put_worker_status(out, rec.status);
    Ok(())
}

pub(crate) fn put_group_id(out: &mut Vec<u8>, gid: GroupId) {
    out.push(gid.kind as u8);
    put_u64(out, gid.id);
}

pub(crate) fn put_replica_endpoint(
    out: &mut Vec<u8>,
    ep: &ReplicaEndpoint,
) -> Result<(), WireError> {
    put_u64(out, ep.node_id);
    put_str(out, &ep.raft_addr, "replica_endpoint.raft_addr")?;
    put_str(out, &ep.client_addr, "replica_endpoint.client_addr")?;
    put_str(out, &ep.region_id, "replica_endpoint.region_id")?;
    put_str(out, &ep.az_id, "replica_endpoint.az_id")?;
    out.push(ep.role as u8);
    Ok(())
}

pub(crate) fn put_replicas(
    out: &mut Vec<u8>,
    replicas: &[ReplicaEndpoint],
) -> Result<(), WireError> {
    if replicas.len() > MAX_GROUP_REPLICAS {
        return Err(WireError::InvalidField("group_replicas.len"));
    }
    let count =
        u32::try_from(replicas.len()).map_err(|_| WireError::InvalidField("group_replicas.len"))?;
    put_u32(out, count);
    for ep in replicas {
        put_replica_endpoint(out, ep)?;
    }
    Ok(())
}

pub(crate) fn put_region_status_record(
    out: &mut Vec<u8>,
    rec: &RegionStatusRecord,
) -> Result<(), WireError> {
    put_str(out, &rec.region_id, "region_status.region_id")?;
    out.push(rec.state.as_u8());
    put_u64(out, rec.epoch);
    put_u64(out, rec.updated_at_unix_ms);
    put_str(out, &rec.reason, "region_status.reason")?;
    Ok(())
}

pub(crate) fn put_region_status_event(
    out: &mut Vec<u8>,
    ev: &RegionStatusEvent,
) -> Result<(), WireError> {
    put_str(out, &ev.region_id, "region_status_event.region_id")?;
    match ev.previous_state {
        None => out.push(0),
        Some(st) => {
            out.push(1);
            out.push(st.as_u8());
        }
    }
    out.push(ev.state.as_u8());
    put_u64(out, ev.epoch);
    put_u64(out, ev.updated_at_unix_ms);
    put_str(out, &ev.reason, "region_status_event.reason")?;
    Ok(())
}

pub(crate) fn put_membership_event(
    out: &mut Vec<u8>,
    ev: &MembershipEvent,
) -> Result<(), WireError> {
    match ev {
        MembershipEvent::WorkerJoined(rec) => {
            out.push(1);
            put_worker_record(out, rec)?;
            put_trailing_gpu_classes(out, &rec.probe.gpu_classes)?;
        }
        MembershipEvent::WorkerDraining {
            worker_id,
            lease_term,
            drain_until_ms,
        } => {
            out.push(2);
            put_u64(out, *worker_id);
            put_u64(out, lease_term.0);
            put_u64(out, *drain_until_ms);
        }
        MembershipEvent::WorkerDeparted {
            worker_id,
            lease_term,
            reason,
        } => {
            out.push(3);
            put_u64(out, *worker_id);
            put_u64(out, lease_term.0);
            out.push(*reason as u8);
        }
        MembershipEvent::GroupReplicasUpdated { group_id, replicas } => {
            out.push(4);
            put_group_id(out, *group_id);
            put_replicas(out, replicas)?;
        }
        MembershipEvent::RegionStatusChanged(ev) => {
            out.push(5);
            put_region_status_event(out, ev)?;
        }
        MembershipEvent::WorkerCordoned {
            worker_id,
            lease_term,
        } => {
            out.push(6);
            put_u64(out, *worker_id);
            put_u64(out, lease_term.0);
        }
        MembershipEvent::WorkerUncordoned {
            worker_id,
            lease_term,
        } => {
            out.push(7);
            put_u64(out, *worker_id);
            put_u64(out, lease_term.0);
        }
    }
    Ok(())
}

pub(crate) fn put_rpc_error_info(out: &mut Vec<u8>, err: &RpcErrorInfo) -> Result<(), WireError> {
    out.push(err.code as u8);
    put_opt_u64(out, err.leader_hint);
    put_str(out, &err.message, "rpc_error.message")?;
    Ok(())
}

pub(crate) struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub(crate) fn get_slice(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(len).ok_or(WireError::BufferTooShort {
            expected: usize::MAX,
            actual: self.buf.len(),
        })?;
        if end > self.buf.len() {
            return Err(WireError::BufferTooShort {
                expected: end,
                actual: self.buf.len(),
            });
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub(crate) fn get_array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        let s = self.get_slice(N)?;
        Ok(s.try_into().unwrap())
    }

    pub(crate) fn get_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.get_array::<1>()?[0])
    }

    pub(crate) fn get_bool(&mut self, field: &'static str) -> Result<bool, WireError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.get_array::<2>()?))
    }

    pub(crate) fn get_u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.get_array::<4>()?))
    }

    pub(crate) fn get_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.get_array::<8>()?))
    }

    pub(crate) fn get_opt_u64(&mut self, field: &'static str) -> Result<Option<u64>, WireError> {
        match self.get_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.get_u64()?)),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: u64::from(v),
            }),
        }
    }

    /// Decode an optional trailing [`LeaseTerm`] fence, accepting legacy payloads with
    /// zero remaining bytes (`None`) as well as explicit `0` (`None`) and `1 + u64` (`Some`).
    pub(crate) fn get_trailing_opt_lease_term(
        &mut self,
        field: &'static str,
    ) -> Result<Option<LeaseTerm>, WireError> {
        if self.remaining() == 0 {
            return Ok(None);
        }
        self.get_opt_u64(field).map(|opt| opt.map(LeaseTerm))
    }

    pub(crate) fn get_str(&mut self, field: &'static str) -> Result<String, WireError> {
        let len = self.get_u16()? as usize;
        let bytes = self.get_slice(len)?;
        std::str::from_utf8(bytes)
            .map(ToOwned::to_owned)
            .map_err(|_| WireError::InvalidField(field))
    }

    pub(crate) fn get_host_probe(&mut self) -> Result<HostProbe, WireError> {
        let arch = match self.get_u8()? {
            1 => HostArch::Arm64,
            2 => HostArch::X86_64,
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "host_probe.arch",
                    value: u64::from(v),
                });
            }
        };
        let cpu_feature_fingerprint = self.get_array::<32>()?;
        let total_memory_mib = self.get_u32()?;
        let total_cpu_millis = self.get_u32()?;
        let capabilities = HostCapabilities::from_byte(self.get_u8()?)?;
        let reclaimable = self.get_bool("host_probe.reclaimable")?;
        let reclaim_notice_ms = self.get_u32()?;
        let gpu_count = self.get_u16()?;
        let kernel_major = self.get_u16()?;
        let kernel_minor = self.get_u16()?;
        let page_size_bytes = self.get_u32()?;
        let user_va_bits = self.get_u8()?;
        let warden_build_digest = self.get_array::<32>()?;
        Ok(HostProbe {
            arch,
            cpu_feature_fingerprint,
            total_memory_mib,
            total_cpu_millis,
            has_kvm: capabilities.has_kvm,
            vivid: capabilities.vivid,
            vivid_partial_restore: capabilities.vivid_partial_restore,
            reclaimable,
            reclaim_notice_ms,
            gpu_count,
            kernel_major,
            kernel_minor,
            page_size_bytes,
            user_va_bits,
            warden_build_digest,
            gpu_classes: Vec::new(),
        })
    }

    pub(crate) fn get_join_request(&mut self) -> Result<JoinRequest, WireError> {
        let min_protocol_version = self.get_u16()?;
        let max_protocol_version = self.get_u16()?;
        let identity = self.get_str("join_request.identity")?;
        let listen_addr = self.get_str("join_request.listen_addr")?;
        let tunnel_addr = self.get_str("join_request.tunnel_addr")?;
        let probe = self.get_host_probe()?;
        Ok(JoinRequest {
            min_protocol_version,
            max_protocol_version,
            identity,
            listen_addr,
            tunnel_addr,
            probe,
        })
    }

    pub(crate) fn get_join_response(&mut self) -> Result<JoinResponse, WireError> {
        Ok(JoinResponse {
            negotiated_protocol_version: self.get_u16()?,
            worker_id: self.get_u64()?,
            lease_term: LeaseTerm(self.get_u64()?),
            lease_duration_ms: self.get_u64()?,
            fence_margin_ms: self.get_u64()?,
            tunnel_key: self.get_array::<32>()?,
            telemetry_interval_ms: self.get_u32()?,
        })
    }

    pub(crate) fn get_locality(&mut self) -> Result<Locality, WireError> {
        Ok(Locality {
            region_id: self.get_str("locality.region_id")?,
            az_id: self.get_str("locality.az_id")?,
            vpc_id: self.get_str("locality.vpc_id")?,
        })
    }

    pub(crate) fn get_worker_status(&mut self) -> Result<WorkerStatus, WireError> {
        match self.get_u8()? {
            0 => Ok(WorkerStatus::Active),
            1 => Ok(WorkerStatus::Draining {
                drain_until_ms: self.get_u64()?,
            }),
            2 => Ok(WorkerStatus::Departed {
                reason: DepartureReason::from_u8(self.get_u8()?)?,
            }),
            3 => Ok(WorkerStatus::Cordoned),
            v => Err(WireError::InvalidDiscriminant {
                field: "worker_record.status",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_worker_record(&mut self) -> Result<WorkerRecord, WireError> {
        Ok(WorkerRecord {
            worker_id: self.get_u64()?,
            identity: self.get_str("worker_record.identity")?,
            listen_addr: self.get_str("worker_record.listen_addr")?,
            tunnel_addr: self.get_str("worker_record.tunnel_addr")?,
            probe: self.get_host_probe()?,
            locality: self.get_locality()?,
            lease_term: LeaseTerm(self.get_u64()?),
            lease_renewal_seq: self.get_u64()?,
            lease_duration_ms: self.get_u64()?,
            fence_margin_ms: self.get_u64()?,
            tunnel_key: self.get_array::<32>()?,
            telemetry_interval_ms: self.get_u32()?,
            status: self.get_worker_status()?,
        })
    }

    pub(crate) fn get_group_id(&mut self) -> Result<GroupId, WireError> {
        let kind = GroupKind::from_u8(self.get_u8()?)?;
        let id = self.get_u64()?;
        Ok(GroupId { kind, id })
    }

    pub(crate) fn get_replica_endpoint(&mut self) -> Result<ReplicaEndpoint, WireError> {
        Ok(ReplicaEndpoint {
            node_id: self.get_u64()?,
            raft_addr: self.get_str("replica_endpoint.raft_addr")?,
            client_addr: self.get_str("replica_endpoint.client_addr")?,
            region_id: self.get_str("replica_endpoint.region_id")?,
            az_id: self.get_str("replica_endpoint.az_id")?,
            role: ReplicaRole::from_u8(self.get_u8()?)?,
        })
    }

    pub(crate) fn get_replicas(&mut self) -> Result<Vec<ReplicaEndpoint>, WireError> {
        let count = self.get_u32()? as usize;
        if count > MAX_GROUP_REPLICAS {
            return Err(WireError::InvalidField("group_replicas.len"));
        }
        // Minimum encoded size per ReplicaEndpoint: 8 (node_id) + 4*2 (empty strings) + 1 (role) = 17 bytes.
        let min_bytes = count.saturating_mul(17);
        if min_bytes > self.remaining() {
            return Err(WireError::BufferTooShort {
                expected: min_bytes,
                actual: self.remaining(),
            });
        }
        let mut out = Vec::with_capacity(count.min(MAX_INITIAL_VEC_CAP));
        for _ in 0..count {
            out.push(self.get_replica_endpoint()?);
        }
        Ok(out)
    }

    pub(crate) fn get_region_status_record(&mut self) -> Result<RegionStatusRecord, WireError> {
        Ok(RegionStatusRecord {
            region_id: self.get_str("region_status.region_id")?,
            state: RegionState::from_u8(self.get_u8()?)?,
            epoch: self.get_u64()?,
            updated_at_unix_ms: self.get_u64()?,
            reason: self.get_str("region_status.reason")?,
        })
    }

    pub(crate) fn get_region_status_event(&mut self) -> Result<RegionStatusEvent, WireError> {
        let region_id = self.get_str("region_status_event.region_id")?;
        let previous_state = match self.get_u8()? {
            0 => None,
            1 => Some(RegionState::from_u8(self.get_u8()?)?),
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "region_status_event.previous_state",
                    value: u64::from(v),
                });
            }
        };
        let state = RegionState::from_u8(self.get_u8()?)?;
        let epoch = self.get_u64()?;
        let updated_at_unix_ms = self.get_u64()?;
        let reason = self.get_str("region_status_event.reason")?;
        Ok(RegionStatusEvent {
            region_id,
            previous_state,
            state,
            epoch,
            updated_at_unix_ms,
            reason,
        })
    }

    pub(crate) fn get_gpu_classes(&mut self) -> Result<Vec<GpuSlotClass>, WireError> {
        let count = self.get_u16()? as usize;
        if count > MAX_GPU_SLOT_CLASSES {
            return Err(WireError::InvalidField("host_probe.gpu_classes"));
        }
        // Minimum encoded size per GpuSlotClass:
        // 2 (count) + 2 (vendor) + 2 (device) + 4 (memory_mib) + 3 * 2 (empty strings) = 16 bytes.
        let min_bytes = count.saturating_mul(16);
        if min_bytes > self.remaining() {
            return Err(WireError::BufferTooShort {
                expected: min_bytes,
                actual: self.remaining(),
            });
        }
        let mut classes = Vec::with_capacity(count);
        for _ in 0..count {
            let slot_count = self.get_u16()?;
            let pci_vendor_id = self.get_u16()?;
            let pci_device_id = self.get_u16()?;
            let memory_mib = self.get_u32()?;
            let model = self.get_str("gpu_slot_class.model")?;
            let driver_version = self.get_str("gpu_class.driver_version")?;
            let mig_profile = self.get_str("gpu_class.mig_profile")?;
            classes.push(GpuSlotClass {
                class: GpuClass {
                    pci_vendor_id,
                    pci_device_id,
                    memory_mib,
                    driver_version,
                    mig_profile,
                },
                model,
                count: slot_count,
            });
        }
        validate_gpu_classes(&classes)?;
        Ok(classes)
    }

    pub(crate) fn get_trailing_gpu_classes(&mut self) -> Result<Vec<GpuSlotClass>, WireError> {
        if self.remaining() == 0 {
            return Ok(Vec::new());
        }
        self.get_gpu_classes()
    }

    pub(crate) fn get_trailing_worker_gpu_classes_table(
        &mut self,
    ) -> Result<Vec<(WorkerId, Vec<GpuSlotClass>)>, WireError> {
        if self.remaining() == 0 {
            return Ok(Vec::new());
        }
        let count = self.get_u32()? as usize;
        // Minimum encoded size per entry: 8 (worker_id) + 2 (gpu_classes len) = 10 bytes.
        let min_bytes = count.saturating_mul(10);
        if min_bytes > self.remaining() {
            return Err(WireError::BufferTooShort {
                expected: min_bytes,
                actual: self.remaining(),
            });
        }
        let mut entries = Vec::with_capacity(count.min(MAX_INITIAL_VEC_CAP));
        for _ in 0..count {
            let worker_id = self.get_u64()?;
            let classes = self.get_gpu_classes()?;
            entries.push((worker_id, classes));
        }
        Ok(entries)
    }

    pub(crate) fn get_membership_event(&mut self) -> Result<MembershipEvent, WireError> {
        match self.get_u8()? {
            1 => {
                let mut rec = self.get_worker_record()?;
                rec.probe.gpu_classes = self.get_trailing_gpu_classes()?;
                Ok(MembershipEvent::WorkerJoined(rec))
            }
            2 => Ok(MembershipEvent::WorkerDraining {
                worker_id: self.get_u64()?,
                lease_term: LeaseTerm(self.get_u64()?),
                drain_until_ms: self.get_u64()?,
            }),
            3 => Ok(MembershipEvent::WorkerDeparted {
                worker_id: self.get_u64()?,
                lease_term: LeaseTerm(self.get_u64()?),
                reason: DepartureReason::from_u8(self.get_u8()?)?,
            }),
            4 => Ok(MembershipEvent::GroupReplicasUpdated {
                group_id: self.get_group_id()?,
                replicas: self.get_replicas()?,
            }),
            5 => Ok(MembershipEvent::RegionStatusChanged(
                self.get_region_status_event()?,
            )),
            6 => Ok(MembershipEvent::WorkerCordoned {
                worker_id: self.get_u64()?,
                lease_term: LeaseTerm(self.get_u64()?),
            }),
            7 => Ok(MembershipEvent::WorkerUncordoned {
                worker_id: self.get_u64()?,
                lease_term: LeaseTerm(self.get_u64()?),
            }),
            v => Err(WireError::InvalidDiscriminant {
                field: "membership.event",
                value: u64::from(v),
            }),
        }
    }

    pub(crate) fn get_rpc_error_info(&mut self) -> Result<RpcErrorInfo, WireError> {
        let code = RpcErrorCode::from_u8(self.get_u8()?)?;
        let leader_hint = self.get_opt_u64("rpc_error.leader_hint")?;
        let message = self.get_str("rpc_error.message")?;
        Ok(RpcErrorInfo {
            code,
            leader_hint,
            message,
        })
    }

    pub(crate) fn ensure_empty(&self) -> Result<(), WireError> {
        if self.remaining() != 0 {
            return Err(WireError::TrailingBytes(self.remaining()));
        }
        Ok(())
    }
}

/// Standard IEEE 802.3 CRC-32 checksum used to protect membership snapshots.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}
