#![forbid(unsafe_code)]

//! `SpawnItem::runtime` and the capability byte of `HostProbe`.

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, HashAlgorithm, HostArch, HostCapabilities, HostProbe,
    JobId, JobLimits, JobRuntime, JoinRequest, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, WireError, WorkerMessage,
};

fn batch(source: SpawnSource, runtime: JobRuntime) -> WorkerMessage {
    WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [7; 16],
            job_id: JobId::new(3, 9),
            attempt: Attempt(1),
            epoch: PlacementEpoch(2),
            source,
            mode: SpawnMode::Clone,
            runtime,
            limits: JobLimits {
                cpu_millis: 1_000,
                memory_mib: 512,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 11,
            environment_id: 2,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
        }],
    })
}

fn join(has_kvm: bool, vivid: bool, vivid_partial_restore: bool) -> WorkerMessage {
    WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "worker-a".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x33; 32],
            total_memory_mib: 65_536,
            total_cpu_millis: 16_000,
            has_kvm,
            vivid,
            vivid_partial_restore,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 8,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x44; 32],
            gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0; 32],
            vivid_cpu_tags: Vec::new(),
        },
    })
}

/// The runtime is one byte after the mode: 84 bytes from the end of a one-item batch
/// (the byte, limits 8, deadline 8, tenant 8, environment 4, mesh ids 32, GPU request 18,
/// sealed_secrets length 4, vivid_cpu_tag length 1).
#[test]
fn spawn_item_carries_its_runtime_after_the_mode() {
    let spec = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [0x5a; 32],
    );
    let cases = [
        (SpawnSource::ColdBoot { spec }, JobRuntime::Warden),
        (SpawnSource::Bare { spec }, JobRuntime::Bare),
        (SpawnSource::ColdBoot { spec }, JobRuntime::Vivid),
        (
            SpawnSource::Manifest {
                manifest: spec,
                spec: BlobId::ZERO,
            },
            JobRuntime::Vivid,
        ),
    ];
    for (source, runtime) in cases {
        let msg = batch(source, runtime);
        let frame = msg.encode_frame(1).unwrap();
        let at = frame.len() - 84;
        assert_eq!(frame[at], runtime as u8, "{runtime:?}");
        assert_eq!(frame[at - 1], SpawnMode::Clone as u8, "{runtime:?}");
        assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, msg);

        let mut unknown = frame.clone();
        unknown[at] = 3;
        assert_eq!(
            WorkerMessage::decode_frame(&unknown).err(),
            Some(WireError::InvalidDiscriminant {
                field: "spawn_item.runtime",
                value: 3
            })
        );
    }
}

/// The codec does not judge a source against a runtime: that is the worker's refusal of one
/// item, not the loss of the batch.
#[test]
fn a_source_and_runtime_that_disagree_still_cross_the_wire() {
    let msg = batch(SpawnSource::Bare { spec: BlobId::ZERO }, JobRuntime::Warden);
    let frame = msg.encode_frame(1).unwrap();
    assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, msg);
}

#[test]
fn capability_byte_accepts_four_values_and_names_the_rest() {
    let field = "host_probe.capabilities";
    for byte in 0..=u8::MAX {
        let got = HostCapabilities::from_byte(byte);
        match byte {
            0 | 1 | 3 | 7 => {
                let caps = got.unwrap();
                assert_eq!(caps.to_byte(), byte);
                assert_eq!(caps.has_kvm, byte & 1 != 0);
                assert_eq!(caps.vivid, byte & 2 != 0);
                assert_eq!(caps.vivid_partial_restore, byte & 4 != 0);
            }
            2 | 4..=6 => assert_eq!(got, Err(WireError::InvalidField(field)), "{byte}"),
            _ => assert_eq!(
                got,
                Err(WireError::InvalidDiscriminant {
                    field,
                    value: u64::from(byte)
                }),
                "{byte}"
            ),
        }
    }
}

/// `0` and `1` are what the byte held when it was `has_kvm` alone.
#[test]
fn join_carries_the_capabilities_in_the_byte_that_held_has_kvm() {
    let plain = join(false, false, false).encode_frame(1).unwrap();
    let kvm = join(true, false, false).encode_frame(1).unwrap();
    let differing: Vec<usize> = (0..plain.len()).filter(|&i| plain[i] != kvm[i]).collect();
    let [at] = differing[..] else {
        panic!("has_kvm changes {} bytes", differing.len());
    };
    assert_eq!((plain[at], kvm[at]), (0, 1));

    for (has_kvm, vivid, partial, byte) in [
        (false, false, false, 0),
        (true, false, false, 1),
        (true, true, false, 3),
        (true, true, true, 7),
    ] {
        let msg = join(has_kvm, vivid, partial);
        let frame = msg.encode_frame(1).unwrap();
        assert_eq!(frame[at], byte);
        assert_eq!(WorkerMessage::decode_frame(&frame).unwrap().1, msg);
    }

    let field = "host_probe.capabilities";
    for (has_kvm, vivid, partial) in [
        (false, true, false),
        (false, false, true),
        (true, false, true),
        (false, true, true),
    ] {
        assert_eq!(
            join(has_kvm, vivid, partial).encode_frame(1),
            Err(WireError::InvalidField(field))
        );
    }
    for (byte, err) in [
        (2, WireError::InvalidField(field)),
        (5, WireError::InvalidField(field)),
        (8, WireError::InvalidDiscriminant { field, value: 8 }),
    ] {
        let mut frame = kvm.clone();
        frame[at] = byte;
        assert_eq!(WorkerMessage::decode_frame(&frame).err(), Some(err));
    }
}
