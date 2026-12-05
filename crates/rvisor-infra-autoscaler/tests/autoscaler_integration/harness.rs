use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use rvisor_infra_autoscaler::{
    AutoscalerError, AwsTransport, CordonAck, DrainBackend, HostedJob, HttpMethod, HttpRequest,
    HttpResponse, MaintenanceNotice, SnapshotUploadOutcome, json_quote, parse_json,
};
use rvisor_protocol::{
    BlobClass, BlobId, BlobTag, Digest, HashAlgorithm, HostArch, HostProbe, JobId, LeaseTerm,
    PlacementEpoch, ShapeClassId, WorkerId,
};

// ---------------------------------------------------------------------------
// Shared test fixtures & mocks
// ---------------------------------------------------------------------------

pub(crate) fn make_probe(
    arch: HostArch,
    has_kvm: bool,
    reclaimable: bool,
    gpu_count: u16,
    cpu_millis: u32,
    mem_mib: u32,
    build: Digest,
) -> HostProbe {
    HostProbe {
        arch,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: mem_mib,
        total_cpu_millis: cpu_millis,
        has_kvm,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 120_000 } else { 0 },
        gpu_count,
        kernel_major: 6,
        kernel_minor: 18,
        page_size_bytes: 4096,
        user_va_bits: match arch {
            HostArch::Arm64 => 48,
            HostArch::X86_64 => 47,
        },
        warden_build_digest: build,
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes: Vec::new(),
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

pub(crate) fn make_blob(seed: u8) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [seed; 32],
    )
}

#[derive(Clone)]
pub(crate) struct MockEc2State {
    pub(crate) next_id: u64,
    pub(crate) instances: BTreeMap<String, (ShapeClassId, String, String, String, String)>,
    pub(crate) imds_token: String,
    pub(crate) imds_token_calls: u32,
    pub(crate) imds_spot_action: Option<String>,
    pub(crate) imds_rebalance: Option<String>,
    pub(crate) describe_override: Option<(u16, String)>,
    pub(crate) launch_requests: Vec<(ShapeClassId, String, u32)>,
    pub(crate) terminate_requests: Vec<Vec<String>>,
}

impl Default for MockEc2State {
    fn default() -> Self {
        Self {
            next_id: 1,
            instances: BTreeMap::new(),
            imds_token: "imds-v2-session-token".to_owned(),
            imds_token_calls: 0,
            imds_spot_action: None,
            imds_rebalance: None,
            describe_override: None,
            launch_requests: Vec::new(),
            terminate_requests: Vec::new(),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct MockAwsTransport {
    pub(crate) state: Arc<Mutex<MockEc2State>>,
}

impl MockAwsTransport {
    pub(crate) fn set_instance_state(&self, id: &str, new_state: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(entry) = st.instances.get_mut(id) {
            entry.4 = new_state.to_owned();
        } else {
            st.instances.insert(
                id.to_owned(),
                (
                    1,
                    "spot".to_owned(),
                    "us-east-1a".to_owned(),
                    "vpc-1".to_owned(),
                    new_state.to_owned(),
                ),
            );
        }
    }

    pub(crate) fn set_imds_spot_action(&self, body: Option<String>) {
        self.state.lock().unwrap().imds_spot_action = body;
    }

    pub(crate) fn set_imds_rebalance(&self, body: Option<String>) {
        self.state.lock().unwrap().imds_rebalance = body;
    }

    pub(crate) fn set_describe_override(&self, override_resp: Option<(u16, String)>) {
        self.state.lock().unwrap().describe_override = override_resp;
    }

    pub(crate) fn imds_token_calls(&self) -> u32 {
        self.state.lock().unwrap().imds_token_calls
    }
}

impl AwsTransport for MockAwsTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, AutoscalerError> {
        let mut st = self.state.lock().unwrap();
        if request.url.ends_with("/latest/api/token") && request.method == HttpMethod::Put {
            st.imds_token_calls += 1;
            return Ok(HttpResponse::ok_text(st.imds_token.clone()));
        }
        if request
            .url
            .ends_with("/latest/meta-data/spot/instance-action")
        {
            let valid_token = request.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("x-aws-ec2-metadata-token") && v == &st.imds_token
            });
            if !valid_token {
                return Ok(HttpResponse {
                    status: 401,
                    headers: Vec::new(),
                    body: b"Unauthorized".to_vec(),
                });
            }
            return match &st.imds_spot_action {
                Some(body) => Ok(HttpResponse::ok_json(body.clone())),
                None => Ok(HttpResponse::not_found()),
            };
        }
        if request
            .url
            .ends_with("/latest/meta-data/events/recommendations/rebalance")
        {
            return match &st.imds_rebalance {
                Some(body) => Ok(HttpResponse::ok_json(body.clone())),
                None => Ok(HttpResponse::not_found()),
            };
        }
        if request.url.ends_with("/ec2/run-instances") {
            let body_str = std::str::from_utf8(&request.body).unwrap();
            let doc = parse_json(body_str)?;
            let class_id = doc.get("shapeClass").unwrap().as_u64().unwrap() as ShapeClassId;
            let market = doc.get_str("marketType").unwrap().to_owned();
            let count = doc.get("count").unwrap().as_u64().unwrap() as u32;
            let az = doc.get_str("availabilityZone").unwrap().to_owned();
            let vpc = doc.get_str("vpcId").unwrap().to_owned();
            st.launch_requests.push((class_id, market.clone(), count));

            let mut entries = Vec::new();
            for _ in 0..count {
                let seq = st.next_id;
                st.next_id += 1;
                let id = format!("i-c{class_id}-{market}-{seq:04}");
                st.instances.insert(
                    id.clone(),
                    (
                        class_id,
                        market.clone(),
                        az.clone(),
                        vpc.clone(),
                        "running".to_owned(),
                    ),
                );
                entries.push(format!(
                    "{{\"instanceId\":{},\"state\":\"running\",\"availabilityZone\":{},\"vpcId\":{},\"privateIp\":\"10.0.{}.{}\"}}",
                    json_quote(&id),
                    json_quote(&az),
                    json_quote(&vpc),
                    class_id,
                    seq % 250
                ));
            }
            return Ok(HttpResponse::ok_json(format!(
                "{{\"instances\":[{}]}}",
                entries.join(",")
            )));
        }
        if request.url.ends_with("/ec2/terminate-instances") {
            let body_str = std::str::from_utf8(&request.body).unwrap();
            let doc = parse_json(body_str)?;
            let ids: Vec<String> = doc
                .get("instanceIds")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            st.terminate_requests.push(ids.clone());
            for id in &ids {
                if let Some(entry) = st.instances.get_mut(id) {
                    entry.4 = "terminated".to_owned();
                }
            }
            let quoted: Vec<String> = ids.iter().map(|s| json_quote(s)).collect();
            return Ok(HttpResponse::ok_json(format!(
                "{{\"terminatedInstanceIds\":[{}]}}",
                quoted.join(",")
            )));
        }
        if request.url.ends_with("/ec2/describe-instances") {
            if let Some((code, ref resp_body)) = st.describe_override {
                return Ok(HttpResponse {
                    status: code,
                    headers: Vec::new(),
                    body: resp_body.as_bytes().to_vec(),
                });
            }
            let body_str = std::str::from_utf8(&request.body).unwrap();
            let doc = parse_json(body_str)?;
            let ids: Vec<String> = doc
                .get("instanceIds")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect();
            let mut entries = Vec::new();
            for id in &ids {
                if let Some((_, _, _, _, state)) = st.instances.get(id) {
                    entries.push(format!(
                        "{{\"instanceId\":{},\"state\":{},\"reason\":\"mock-state\"}}",
                        json_quote(id),
                        json_quote(state)
                    ));
                } else {
                    return Ok(HttpResponse::ok_json(
                        r#"{"errorCode":"InvalidInstanceID.NotFound"}"#,
                    ));
                }
            }
            return Ok(HttpResponse::ok_json(format!(
                "{{\"instances\":[{}]}}",
                entries.join(",")
            )));
        }

        Ok(HttpResponse::not_found())
    }
}

pub(crate) struct RecordingDrainBackend {
    pub(crate) drain_rate_bytes_per_sec: u64,
    pub(crate) flushed_exits_reply: u32,
    pub(crate) vanish_on_job: Option<JobId>,
    pub(crate) cordons: Vec<(WorkerId, LeaseTerm, u64)>,
    pub(crate) rebalance_cordons: Vec<(WorkerId, u64)>,
    pub(crate) maintenance_notices: Vec<(WorkerId, JobId, MaintenanceNotice)>,
    pub(crate) uploaded_order: Vec<JobId>,
    pub(crate) resumed: Vec<(JobId, WorkerId, PlacementEpoch, BlobId)>,
    pub(crate) stopped_with_snapshot: Vec<(JobId, BlobId)>,
    pub(crate) terminated: Vec<(WorkerId, JobId)>,
    manifest_seq: u8,
}

impl RecordingDrainBackend {
    pub(crate) fn new(drain_rate_bytes_per_sec: u64, flushed_exits_reply: u32) -> Self {
        Self {
            drain_rate_bytes_per_sec,
            flushed_exits_reply,
            vanish_on_job: None,
            cordons: Vec::new(),
            rebalance_cordons: Vec::new(),
            maintenance_notices: Vec::new(),
            uploaded_order: Vec::new(),
            resumed: Vec::new(),
            stopped_with_snapshot: Vec::new(),
            terminated: Vec::new(),
            manifest_seq: 0x40,
        }
    }
}

impl DrainBackend for RecordingDrainBackend {
    fn cordon_and_flush(
        &mut self,
        worker_id: WorkerId,
        lease_term: LeaseTerm,
        drain_until_unix_ms: u64,
    ) -> Result<CordonAck, AutoscalerError> {
        self.cordons
            .push((worker_id, lease_term, drain_until_unix_ms));
        Ok(CordonAck {
            accepted: true,
            flushed_exits: self.flushed_exits_reply,
        })
    }

    fn apply_rebalance_cordon(
        &mut self,
        worker_id: WorkerId,
        new_pass_interval_ms: u64,
    ) -> Result<(), AutoscalerError> {
        self.rebalance_cordons
            .push((worker_id, new_pass_interval_ms));
        Ok(())
    }

    fn notify_maintenance(
        &mut self,
        worker_id: WorkerId,
        job_id: JobId,
        notice: &MaintenanceNotice,
    ) -> Result<(), AutoscalerError> {
        self.maintenance_notices.push((worker_id, job_id, *notice));
        Ok(())
    }

    fn stop_and_upload_snapshot(
        &mut self,
        _source_worker: WorkerId,
        job: &HostedJob,
        cutoff_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Result<SnapshotUploadOutcome, AutoscalerError> {
        if self.vanish_on_job == Some(job.job_id) {
            return Ok(SnapshotUploadOutcome::WorkerVanished {
                reason: "simulated mid-drain power loss".to_owned(),
            });
        }
        let duration_ms = if self.drain_rate_bytes_per_sec == 0 {
            u64::MAX
        } else {
            (u128::from(job.dirty_bytes) * 1000).div_ceil(u128::from(self.drain_rate_bytes_per_sec))
                as u64
        };
        if now_unix_ms.saturating_add(duration_ms) > cutoff_unix_ms {
            let spent = cutoff_unix_ms.saturating_sub(now_unix_ms);
            return Ok(SnapshotUploadOutcome::DeadlineExceeded { elapsed_ms: spent });
        }
        self.uploaded_order.push(job.job_id);
        let seed = self.manifest_seq;
        self.manifest_seq = self.manifest_seq.wrapping_add(1);
        Ok(SnapshotUploadOutcome::Committed {
            manifest: make_blob(seed),
            duration_ms,
            bytes_uploaded: job.dirty_bytes,
        })
    }

    fn commit_and_resume(
        &mut self,
        job: &HostedJob,
        target_worker: WorkerId,
        new_epoch: PlacementEpoch,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.resumed
            .push((job.job_id, target_worker, new_epoch, manifest));
        Ok(())
    }

    fn record_stopped_with_snapshot(
        &mut self,
        job: &HostedJob,
        manifest: BlobId,
    ) -> Result<(), AutoscalerError> {
        self.stopped_with_snapshot.push((job.job_id, manifest));
        Ok(())
    }

    fn terminate_job(
        &mut self,
        source_worker: WorkerId,
        job: &HostedJob,
    ) -> Result<(), AutoscalerError> {
        self.terminated.push((source_worker, job.job_id));
        Ok(())
    }
}
