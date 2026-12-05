use std::sync::Arc;

use rvisor_infra_ami::{BinaryVersion, cpu_caps};
use rvisor_infra_scheduler::{
    BurstPlacementContext, EqPeakHoldEstimator, JobPlacementConstraints, UsageEstimator,
    WorkerCapacityLedger, WorkerHardwareProfile, WorkerPlacementMeta,
};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, GpuClass, GpuSlotClass,
    HashAlgorithm, HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier,
    PreemptionOutcome, RECORD_VERSION, WorkerId,
};

pub(crate) fn make_gpu_probe(gpu_count: u16, gpu_classes: Vec<GpuSlotClass>) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x42; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count,
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0x11; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes,
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

pub(crate) fn h100_whole(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 81_920,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

pub(crate) fn h100_mig_1g10gb(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: 10_240,
            driver_version: "580.105.08".into(),
            mig_profile: "1g.10gb".into(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

pub(crate) fn l4_whole(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x27b8,
            memory_mib: 23_034,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA L4".into(),
        count,
    }
}

pub(crate) fn sample_job_request() -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        request_id: [0xAA; 16],
        job_id: JobId::new(1, 1),
        tenant_id: 1,
        policy_id: 1,
        shape_class: 1,
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        cpu_millis: 2_000,
        memory_mib: 4_096,
        deadline_unix_ms: u64::MAX,
        batch_start_deadline_unix_ms: 0,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        manifest_digest: [0u8; 32],
        spec_digest: [0u8; 32],
        expected_incarnation: 0,
        affinity_hint: AffinityHint::default(),
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

pub(crate) fn gpu_worker_ledger(
    worker_id: WorkerId,
    gpu_kind: Option<&str>,
    gpu_total: u16,
    allocatable_memory_mib: u64,
    sensitive_numa_isolated: bool,
) -> WorkerCapacityLedger {
    WorkerCapacityLedger::new(WorkerHardwareProfile {
        vivid: false,
        vivid_partial_restore: false,
        worker_id,
        arch: HostArch::X86_64,
        cpu_caps: cpu_caps::X86_AVX512_AI,
        cpu_perf_score: 1.3,
        gpu_kind: gpu_kind.map(str::to_owned),
        gpu_total,
        region: "us-east-1".to_string(),
        reclaimable: false,
        draining: false,
        sensitive_numa_isolated,
        allocatable_cpu_millis: 16_000,
        allocatable_memory_mib,
        allocatable_disk_mib: 204_800,
    })
}

pub(crate) fn gpu_worker_meta(
    version: BinaryVersion,
    region_id: u16,
    gpu_kind: Option<&str>,
    gpu_free: u16,
    gpu_classes: Vec<GpuSlotClass>,
    dedicated_sensitive_pool: bool,
) -> WorkerPlacementMeta {
    WorkerPlacementMeta {
        binary_version: version,
        region_id,
        machine_class: "p5.48xlarge".to_string(),
        cpu_perf_score_milli: 1_300,
        gpu_kind: gpu_kind.map(str::to_owned),
        gpu_free,
        gpu_classes,
        dedicated_sensitive_pool,
        cpu_caps_mask: cpu_caps::X86_AVX512_AI,
    }
}

pub(crate) fn gpu_constraints(
    gpu_kind: Option<&str>,
    gpu_count: u16,
    gpu_exact_class: Option<GpuClass>,
) -> JobPlacementConstraints {
    JobPlacementConstraints {
        gpu_kind: gpu_kind.map(str::to_owned),
        gpu_count,
        gpu_exact_class,
        ..Default::default()
    }
}

pub(crate) fn burst_ctx(
    job_id: JobId,
    constraints: JobPlacementConstraints,
    workers: Vec<WorkerCapacityLedger>,
) -> BurstPlacementContext {
    let estimator: Arc<dyn UsageEstimator> = Arc::new(EqPeakHoldEstimator::default());
    BurstPlacementContext {
        job_id,
        constraints,
        workers,
        estimator,
        now_unix_ms: 1_700_000_000_000,
        rng_seed: 42,
    }
}

pub(crate) fn h100_with_driver(driver_version: &str, count: u16) -> GpuSlotClass {
    let mut slot = h100_whole(count);
    slot.class.driver_version = driver_version.to_owned();
    slot
}

pub(crate) fn h100_with_memory(memory_mib: u32, count: u16) -> GpuSlotClass {
    let mut slot = h100_whole(count);
    slot.class.memory_mib = memory_mib;
    slot
}
