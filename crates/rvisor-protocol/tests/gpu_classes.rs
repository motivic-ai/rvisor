#![forbid(unsafe_code)]

//! `HostProbe::gpu_classes` on `JoinRequest`: carried by a frame at `JOIN_GPU_CLASSES_VERSION`
//! (`V`), dropped by any frame below it.

use rvisor_protocol::{
    FrameHeader, GpuClass, GpuSlotClass, HostArch, HostProbe, JOIN_GPU_CLASSES_VERSION,
    JoinRequest, MAX_GPU_CLASS_STRING_LEN, MAX_GPU_SLOT_CLASSES, MIN_SUPPORTED_PROTOCOL_VERSION,
    PROTOCOL_VERSION, WireError, WorkerMessage, is_supported_version,
};

const V: u16 = JOIN_GPU_CLASSES_VERSION;
const MSG_JOIN_REQ: u16 = 1;
const BAD: WireError = WireError::InvalidField("host_probe.gpu_classes");

fn class(pci_device_id: u16, mig_profile: &str, memory_mib: u32) -> GpuClass {
    GpuClass {
        pci_vendor_id: 0x10de,
        pci_device_id,
        memory_mib,
        driver_version: "580.105.08".into(),
        mig_profile: mig_profile.into(),
    }
}

fn slots(class: GpuClass, model: &str, count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class,
        model: model.into(),
        count,
    }
}

fn mixed_host() -> Vec<GpuSlotClass> {
    let (a100, h100) = ("NVIDIA A100 80GB PCIe", "NVIDIA H100 80GB HBM3");
    vec![
        slots(class(0x20b5, "", 81_920), a100, 2),
        slots(class(0x2330, "1g.10gb", 10_240), h100, 7),
        slots(class(0x2330, "3g.40gb", 40_960), h100, 1),
    ]
}

fn join(gpu_classes: Vec<GpuSlotClass>) -> WorkerMessage {
    WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "worker-gpu".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [0x33; 32],
            total_memory_mib: 1_048_576,
            total_cpu_millis: 96_000,
            has_kvm: true,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 3,
            kernel_major: 6,
            kernel_minor: 18,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [0x44; 32],
            gpu_classes,
        },
    })
}

fn payload(msg: &WorkerMessage, version: u16) -> Vec<u8> {
    let frame = msg.encode_frame_with_version(version, 1).unwrap();
    frame[FrameHeader::WIRE_LEN..].to_vec()
}

fn decode(version: u16, payload: &[u8]) -> Result<WorkerMessage, WireError> {
    WorkerMessage::decode_payload(version, MSG_JOIN_REQ, payload)
}

fn probe(msg: WorkerMessage) -> HostProbe {
    match msg {
        WorkerMessage::JoinRequest(req) => req.probe,
        other => panic!("expected JoinRequest, got {other:?}"),
    }
}

/// A join payload at `V` whose class list is `count` followed by `tail`.
fn raw_join(count: u16, tail: &[u8]) -> Vec<u8> {
    let mut out = payload(&join(Vec::new()), 2);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(tail);
    out
}

fn raw_class(count: u16, model: &[u8], driver_version: &[u8], mig_profile: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&0x10de_u16.to_le_bytes());
    out.extend_from_slice(&0x2330_u16.to_le_bytes());
    out.extend_from_slice(&81_920_u32.to_le_bytes());
    for s in [model, driver_version, mig_profile] {
        out.extend_from_slice(&(s.len() as u16).to_le_bytes());
        out.extend_from_slice(s);
    }
    out
}

#[test]
fn join_round_trips_gpu_classes() {
    assert_eq!(V, 4);
    for classes in [Vec::new(), mixed_host()] {
        let msg = join(classes);
        let frame = msg.encode_frame_with_version(V, 9).unwrap();
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.version, V);
        assert_eq!(decoded, msg);
    }
    assert_eq!(
        join(Vec::new()).encode_frame_with_version(V + 1, 9),
        Err(WireError::UnsupportedVersion(V + 1))
    );
}

/// Below `V` this build says nothing new: a join is refused where the version is not a session
/// version, and has the layout without the list where it is. So version 3 means whatever
/// `PROTOCOL_VERSION` makes of it.
#[test]
fn a_join_below_the_class_list_version_is_a_session_frame_without_the_list() {
    let bare = payload(&join(Vec::new()), 2);
    for version in 0..V {
        let got = join(mixed_host()).encode_frame_with_version(version, 1);
        if is_supported_version(version) {
            let frame = got.unwrap();
            assert_eq!(frame[FrameHeader::WIRE_LEN..], bare[..], "v{version}");
            let read = decode(version, &bare).unwrap();
            assert!(probe(read).gpu_classes.is_empty());
        } else {
            assert_eq!(got, Err(WireError::UnsupportedVersion(version)));
            assert_eq!(
                decode(version, &bare),
                Err(WireError::UnsupportedVersion(version))
            );
        }
    }
}

/// One step per field, each with every later field, and the model, moving the other way.
#[test]
fn wire_order_is_vendor_device_memory_driver_profile() {
    let class = |vendor, device, memory_mib, driver: &str, profile: &str| GpuClass {
        pci_vendor_id: vendor,
        pci_device_id: device,
        memory_mib,
        driver_version: driver.into(),
        mig_profile: profile.into(),
    };
    let ascending = [
        class(1, 9, 9, "z", "z"),
        class(2, 1, 9, "z", "z"),
        class(2, 2, 1, "z", "z"),
        class(2, 2, 2, "a", "z"),
        class(2, 2, 2, "b", "a"),
        class(2, 2, 2, "b", "b"),
        // Strings order by their bytes: a prefix first, length does not decide.
        class(2, 2, 2, "b", "ba"),
        class(2, 2, 2, "b", "c"),
        class(2, 2, 2, "b", "é"),
    ];
    for pair in ascending.windows(2) {
        assert!(pair[0] < pair[1], "{pair:?}");
        let up = vec![
            slots(pair[0].clone(), "z", 1),
            slots(pair[1].clone(), "a", 1),
        ];
        let down = vec![up[1].clone(), up[0].clone()];
        let bytes = payload(&join(up.clone()), V);
        assert_eq!(probe(decode(V, &bytes).unwrap()).gpu_classes, up);
        assert_eq!(join(down).encode_frame_with_version(V, 1), Err(BAD));

        // The same two classes on the wire in descending order.
        let v2_len = payload(&join(Vec::new()), 2).len();
        let first = payload(&join(vec![up[0].clone()]), V)[v2_len + 2..].to_vec();
        let second = payload(&join(vec![up[1].clone()]), V)[v2_len + 2..].to_vec();
        assert_eq!(decode(V, &raw_join(2, &[second, first].concat())), Err(BAD));
    }
}

/// The model is carried and is not part of the class: two entries that differ only in it are
/// one class named twice.
#[test]
fn model_is_carried_and_does_not_tell_classes_apart() {
    let h100 = class(0x2330, "", 81_920);
    let one = join(vec![slots(h100.clone(), "NVIDIA H100 80GB HBM3", 4)]);
    let other = join(vec![slots(h100.clone(), "H100", 4)]);
    assert_ne!(payload(&one, V), payload(&other, V));
    assert_eq!(decode(V, &payload(&other, V)).unwrap(), other);
    assert_eq!(
        probe(one).gpu_classes[0].class,
        probe(other).gpu_classes[0].class
    );

    let twice = vec![
        slots(h100.clone(), "H100", 1),
        slots(h100, "NVIDIA H100", 1),
    ];
    assert_eq!(join(twice).encode_frame_with_version(V, 1), Err(BAD));
}

#[test]
fn join_appends_the_class_list_to_the_v2_layout() {
    let one = vec![slots(class(0x2330, "1g.10gb", 10_240), "H100", 7)];
    let listed = payload(&join(one), V);
    let v2 = payload(&join(Vec::new()), 2);
    assert_eq!(listed[..v2.len()], v2[..]);

    let mut tail = vec![1, 0];
    tail.extend_from_slice(&[7, 0, 0xde, 0x10, 0x30, 0x23, 0x00, 0x28, 0, 0]);
    tail.extend_from_slice(b"\x04\x00H100\x0a\x00580.105.08\x07\x001g.10gb");
    assert_eq!(listed[v2.len()..], tail[..]);
    assert_eq!(payload(&join(Vec::new()), V)[v2.len()..], [0, 0]);
}

#[test]
fn older_frames_drop_gpu_classes_and_keep_gpu_count() {
    for version in MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION {
        let bytes = payload(&join(mixed_host()), version);
        assert_eq!(bytes, payload(&join(Vec::new()), version));
        let probe = probe(decode(version, &bytes).unwrap());
        assert_eq!(probe.gpu_count, 3);
        assert!(probe.gpu_classes.is_empty());
    }
}

#[test]
fn a_layout_read_at_the_wrong_version_is_refused() {
    let listed = payload(&join(mixed_host()), V);
    let v2 = payload(&join(mixed_host()), 2);
    assert_eq!(
        decode(2, &listed),
        Err(WireError::TrailingBytes(listed.len() - v2.len()))
    );
    assert!(matches!(
        decode(V, &v2),
        Err(WireError::BufferTooShort { .. })
    ));
}

#[test]
fn every_truncation_and_any_trailing_byte_is_refused() {
    let mut bytes = payload(&join(mixed_host()), V);
    for len in 0..bytes.len() {
        assert!(
            matches!(
                decode(V, &bytes[..len]),
                Err(WireError::BufferTooShort { .. })
            ),
            "prefix of {len} bytes"
        );
    }
    bytes.push(0);
    assert_eq!(decode(V, &bytes), Err(WireError::TrailingBytes(1)));
}

#[test]
fn limits_are_inclusive() {
    let long = "m".repeat(MAX_GPU_CLASS_STRING_LEN);
    let mut widest = class(0x2330, &long, u32::MAX);
    widest.driver_version = long.clone();
    let mut classes: Vec<_> = (0..MAX_GPU_SLOT_CLASSES as u16 - 1)
        .map(|device| slots(class(device, "", 0), "card", u16::MAX))
        .collect();
    classes.push(slots(widest, &long, 1));
    let msg = join(classes);
    let bytes = payload(&msg, V);
    assert_eq!(decode(V, &bytes).unwrap(), msg);
}

#[test]
fn encode_refuses_a_malformed_class_list_only_where_it_is_carried() {
    let a100 = class(0x20b5, "", 81_920);
    let h100 = class(0x2330, "", 81_920);
    let long = "m".repeat(MAX_GPU_CLASS_STRING_LEN + 1);
    let mut long_driver = a100.clone();
    long_driver.driver_version = long.clone();
    let malformed = [
        vec![slots(a100.clone(), "card", 0)],
        vec![
            slots(h100.clone(), "card", 1),
            slots(a100.clone(), "card", 1),
        ],
        vec![
            slots(a100.clone(), "card", 1),
            slots(a100.clone(), "card", 2),
        ],
        vec![slots(class(0x20b5, "", 0), &long, 1)],
        vec![slots(class(0x20b5, &long, 0), "card", 1)],
        vec![slots(long_driver, "card", 1)],
        (0..=MAX_GPU_SLOT_CLASSES as u16)
            .map(|device| slots(class(device, "", 0), "card", 1))
            .collect(),
    ];
    for classes in malformed {
        let msg = join(classes);
        assert_eq!(msg.encode_frame_with_version(V, 1), Err(BAD), "{msg:?}");
        // A frame that drops the list is the frame of a host that reported none.
        for version in MIN_SUPPORTED_PROTOCOL_VERSION..=PROTOCOL_VERSION {
            assert_eq!(payload(&msg, version), payload(&join(Vec::new()), version));
        }
    }
}

#[test]
fn decode_bounds_every_length_and_refuses_a_malformed_class_list() {
    let good = raw_class(1, b"H100", b"580.105.08", b"");
    assert!(decode(V, &raw_join(1, &good)).is_ok());

    // Lengths over the bounds are refused before the bytes they claim are looked at.
    assert_eq!(
        decode(V, &raw_join(MAX_GPU_SLOT_CLASSES as u16 + 1, &[])),
        Err(BAD)
    );
    let over = (MAX_GPU_CLASS_STRING_LEN as u16 + 1).to_le_bytes();
    let mut long_model = good[..10].to_vec();
    long_model.extend_from_slice(&over);
    assert_eq!(decode(V, &raw_join(1, &long_model)), Err(BAD));

    let zero_count = raw_class(0, b"H100", b"580.105.08", b"");
    assert_eq!(decode(V, &raw_join(1, &zero_count)), Err(BAD));

    let bad_utf8 = raw_class(1, &[0xff, 0xfe], b"580.105.08", b"");
    assert_eq!(decode(V, &raw_join(1, &bad_utf8)), Err(BAD));

    let slice = raw_class(1, b"H100", b"580.105.08", b"1g.10gb");
    let ascending = [good.clone(), slice.clone()].concat();
    assert!(decode(V, &raw_join(2, &ascending)).is_ok());
    let descending = [slice, good.clone()].concat();
    assert_eq!(decode(V, &raw_join(2, &descending)), Err(BAD));
    let duplicate = [good.clone(), good].concat();
    assert_eq!(decode(V, &raw_join(2, &duplicate)), Err(BAD));
}
