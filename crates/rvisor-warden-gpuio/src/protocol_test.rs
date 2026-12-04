use super::*;

#[test]
fn decode_rejects_any_version_other_than_protocol_version() {
    let (req_hdr, req_payload) = Request::Attach {
        role: AttachRole::Active,
    }
    .encode(1)
    .unwrap();
    let (resp_hdr, resp_payload) = Response::Attach(AttachReply {
        epoch: 1,
        role: WardenRole::Active,
        arena_base: DEFAULT_ARENA_BASE,
        arena_size: DEFAULT_ARENA_SIZE as u64,
        max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
        has_ring: true,
    })
    .encode(1, 2)
    .unwrap();

    for bad in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
        let mut bad_req = req_hdr;
        bad_req.version = bad;
        assert_eq!(
            Request::decode(&bad_req, &req_payload),
            Err(BrokerError::UnsupportedVersion {
                found: bad,
                expected: PROTOCOL_VERSION,
            })
        );

        let mut bad_resp = resp_hdr;
        bad_resp.version = bad;
        assert_eq!(
            Response::decode(&bad_resp, &resp_payload),
            Err(BrokerError::UnsupportedVersion {
                found: bad,
                expected: PROTOCOL_VERSION,
            })
        );
    }
}

#[test]
fn request_and_response_roundtrip() {
    let requests = vec![
        Request::Attach {
            role: AttachRole::Active,
        },
        Request::Attach {
            role: AttachRole::Standby,
        },
        Request::CommitActive,
        Request::Detach,
        Request::Ping { nonce: 0xdead_beef },
        Request::GetState,
        Request::OpenDevice {
            path: "/dev/null".into(),
            flags: libc::O_RDWR as u32,
        },
        Request::CloseFd { fd: BrokerFd(7) },
        Request::Ioctl {
            fd: BrokerFd(9),
            request: 0x541B,
            arena_offset: 4096,
            arena_len: 128,
            flags: 0,
            patches: [IoctlPatch::NONE; MAX_IOCTL_PATCHES],
        },
        Request::Ioctl {
            fd: BrokerFd(9),
            request: 0x541B,
            arena_offset: 4096,
            arena_len: 128,
            flags: IOCTL_FLAG_PATCHED,
            patches: [
                IoctlPatch::ptr(16).unwrap(),
                IoctlPatch::fd(80, BrokerFd(9)).unwrap(),
            ],
        },
        Request::ImportFd { flags: 0 },
        Request::ExportFd { fd: BrokerFd(11) },
        Request::MapTransient {
            fd: BrokerFd(12),
            offset: 4096,
            len: 8192,
            prot: 3,
        },
        Request::MapTransientScatter {
            prot: 3,
            runs: vec![
                TransientScatterRun {
                    fd: BrokerFd(12),
                    offset: 4096,
                    len: 8192,
                },
                TransientScatterRun {
                    fd: BrokerFd(14),
                    offset: 0,
                    len: 4096,
                },
            ],
        },
        Request::UnmapTransient {
            mapping_id: TransientMappingId(42),
        },
        Request::ArmPoll {
            fd: BrokerFd(13),
            events: 1,
        },
        Request::TakePollLatch { fd: BrokerFd(13) },
        Request::PollNotifier,
    ];

    for (i, req) in requests.iter().enumerate() {
        let (hdr, payload) = req.encode(i as u64).unwrap();
        let raw_hdr = hdr.encode();
        let decoded_hdr = FrameHeader::decode(&raw_hdr).unwrap();
        assert_eq!(decoded_hdr, hdr);
        let decoded = Request::decode(&decoded_hdr, &payload).unwrap();
        assert_eq!(&decoded, req);
    }

    let responses = vec![
        Response::Ok,
        Response::Error {
            code: BrokerErrorCode::OsError,
            errno: libc::ENOTTY,
            detail: "inappropriate ioctl".into(),
        },
        Response::Attach(AttachReply {
            epoch: 1,
            role: WardenRole::Active,
            arena_base: DEFAULT_ARENA_BASE,
            arena_size: DEFAULT_ARENA_SIZE as u64,
            max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
            has_ring: true,
        }),
        Response::Commit(CommitReply {
            epoch: 2,
            has_ring: true,
        }),
        Response::Pong {
            nonce: 99,
            epoch: 2,
        },
        Response::State(BrokerStateSnapshot {
            protocol_version: PROTOCOL_VERSION,
            job_id: JobId::new(1, 42),
            epoch: 3,
            arena_base: DEFAULT_ARENA_BASE,
            arena_size: 4096 * 16,
            max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
            worker_count: 8,
            has_active: true,
            has_standby: true,
            your_role: WardenRole::Standby,
            transient_mapping_count: 1,
            fds: vec![BrokerFdInfo {
                fd: BrokerFd(15),
                kind: FdKind::Device,
                open_flags: 2,
                poll_armed_events: 1,
                poll_latched_events: 1,
            }],
        }),
        Response::Fd(BrokerFd(17)),
        Response::FdExported(BrokerFd(18)),
        Response::Ioctl(IoctlResult { ret: 4 }),
        Response::TransientMapped(TransientMapInfo {
            mapping_id: TransientMappingId(5),
            broker_va: 0x7000_0000_0000,
            len: 4096,
        }),
        Response::PollLatched(PollLatchResult {
            events: 1,
            latch_count: 3,
        }),
        Response::PollNotifier,
    ];

    for (i, resp) in responses.iter().enumerate() {
        let fd_count = match resp {
            Response::Attach(r) => {
                if r.has_ring {
                    2
                } else {
                    1
                }
            }
            Response::Commit(c) => usize::from(c.has_ring),
            Response::FdExported(_) | Response::PollNotifier => 1,
            _ => 0,
        };
        let (hdr, payload) = resp.encode(i as u64, fd_count).unwrap();
        let decoded_hdr = FrameHeader::decode(&hdr.encode()).unwrap();
        let decoded = Response::decode(&decoded_hdr, &payload).unwrap();
        assert_eq!(&decoded, resp);
    }
}

#[test]
fn ioctl_patches_roundtrip_and_reject_malformed() {
    let fd = IoctlPatch::fd(0, BrokerFd(7)).unwrap();
    assert_eq!(
        fd.kind().unwrap(),
        IoctlPatchKind::Fd {
            offset: 0,
            fd: BrokerFd(7)
        }
    );
    assert_eq!(
        IoctlPatch::ptr(24).unwrap().kind().unwrap(),
        IoctlPatchKind::Ptr { offset: 24 }
    );
    assert_eq!(IoctlPatch::NONE.kind().unwrap(), IoctlPatchKind::None);
    assert!(IoctlPatch::fd(MAX_PATCH_OFFSET + 1, BrokerFd(1)).is_err());
    for bad in [
        IoctlPatch { word0: 4, word1: 0 },
        IoctlPatch { word0: 0, word1: 4 },
        IoctlPatch {
            word0: 3 << 28,
            word1: 0,
        },
        IoctlPatch {
            word0: 2 << 28,
            word1: 1,
        },
    ] {
        assert!(bad.kind().is_err(), "{bad:?}");
    }
}

#[test]
fn header_rejects_bad_magic_and_oversized_payload() {
    let mut raw = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: msg_type::PING,
        flags: 0,
        payload_len: 8,
        correlation_id: 1,
    }
    .encode();
    raw[0] = b'X';
    assert!(matches!(
        FrameHeader::decode(&raw),
        Err(BrokerError::Protocol(_))
    ));

    let mut big = FrameHeader {
        version: PROTOCOL_VERSION,
        msg_type: msg_type::PING,
        flags: 0,
        payload_len: MAX_CONTROL_PAYLOAD_LEN + 1,
        correlation_id: 1,
    }
    .encode();
    big[0..4].copy_from_slice(&BROKER_MAGIC);
    assert!(matches!(
        FrameHeader::decode(&big),
        Err(BrokerError::Protocol(_))
    ));
}

#[test]
fn attach_and_attach_reply_reject_non_zero_reserved_bytes() {
    let (req_hdr, mut req_payload) = Request::Attach {
        role: AttachRole::Active,
    }
    .encode(1)
    .unwrap();
    assert_eq!(req_payload.len(), 2);
    req_payload[1] = 1;
    assert!(matches!(
        Request::decode(&req_hdr, &req_payload),
        Err(BrokerError::Protocol(_))
    ));

    let (resp_hdr, resp_payload) = Response::Attach(AttachReply {
        epoch: 1,
        role: WardenRole::Active,
        arena_base: DEFAULT_ARENA_BASE,
        arena_size: DEFAULT_ARENA_SIZE as u64,
        max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
        has_ring: true,
    })
    .encode(1, 2)
    .unwrap();
    assert_eq!(resp_payload.len(), 32);
    for idx in [2, 3] {
        let mut bad = resp_payload.clone();
        bad[idx] = 1;
        assert!(matches!(
            Response::decode(&resp_hdr, &bad),
            Err(BrokerError::Protocol(_))
        ));
    }
}

#[test]
fn map_transient_scatter_validates_run_bounds() {
    let empty = Request::MapTransientScatter {
        prot: 3,
        runs: Vec::new(),
    };
    assert!(matches!(
        empty.encode(1),
        Err(BrokerError::InvalidArgument(_))
    ));

    let too_many = Request::MapTransientScatter {
        prot: 3,
        runs: vec![
            TransientScatterRun {
                fd: BrokerFd(1),
                offset: 0,
                len: 4096,
            };
            MAX_TRANSIENT_SCATTER_RUNS + 1
        ],
    };
    assert!(matches!(
        too_many.encode(1),
        Err(BrokerError::InvalidArgument(_))
    ));
}
