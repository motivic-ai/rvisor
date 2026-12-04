#![forbid(unsafe_code)]

//! M8 (U6) protocol version `N` / `N-1` negotiation regression tests for `RVVM`
//! (`rvisor-infra-volume`).

use std::fs;
use std::io::Write;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_blob::LocalDirStore;
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, MIN_VOLUME_PROTO_VERSION, ManualClock,
    VOLUME_FRAME_MAGIC, VOLUME_PROTO_VERSION, VolumeClient, VolumeConfig, VolumeFrameHeader,
    VolumeMessage, VolumeRequest, VolumeResponse, VolumeServer, VolumeService, VolumeServiceConfig,
    is_supported_volume_version, negotiate_volume_version,
};
use rvisor_protocol::WireError;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vol-compat-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn rvvm_version_window_and_frame_codec_boundaries() {
    // Document current version floor v6 (v1 through v5 refused with no compatibility branch).
    assert_eq!(MIN_VOLUME_PROTO_VERSION, 6);
    assert_eq!(VOLUME_PROTO_VERSION, 6);
    assert!(is_supported_volume_version(6));
    assert!(!is_supported_volume_version(5));
    assert!(!is_supported_volume_version(4));
    assert!(!is_supported_volume_version(3));
    assert!(!is_supported_volume_version(2));
    assert!(!is_supported_volume_version(1));
    assert!(!is_supported_volume_version(0));
    assert!(!is_supported_volume_version(VOLUME_PROTO_VERSION + 1));

    // Negotiation window checks (current N=6, overlapping future range, legacy versions, ancient 0, future N+1, inverted).
    assert_eq!(negotiate_volume_version(6, 6), Some(6));
    assert_eq!(negotiate_volume_version(6, 7), Some(6));
    assert_eq!(negotiate_volume_version(5, 6), Some(6));
    assert_eq!(negotiate_volume_version(5, 5), None);
    assert_eq!(negotiate_volume_version(4, 4), None);
    assert_eq!(negotiate_volume_version(3, 3), None);
    assert_eq!(negotiate_volume_version(1, 2), None);
    assert_eq!(negotiate_volume_version(1, 1), None);
    assert_eq!(negotiate_volume_version(0, 1), None);
    assert_eq!(negotiate_volume_version(0, 0), None);
    assert_eq!(
        negotiate_volume_version(VOLUME_PROTO_VERSION + 1, VOLUME_PROTO_VERSION + 2),
        None
    );
    assert_eq!(negotiate_volume_version(7, 6), None);

    // Frame encoder rejects unsupported versions cleanly (0, legacy versions, and future N+1).
    let hello = VolumeMessage::Hello {
        min_version: MIN_VOLUME_PROTO_VERSION,
        max_version: VOLUME_PROTO_VERSION,
    };
    assert!(matches!(
        hello.encode_frame_version(0, 1),
        Err(WireError::UnsupportedVersion(0))
    ));
    assert!(matches!(
        hello.encode_frame_version(1, 1),
        Err(WireError::UnsupportedVersion(1))
    ));
    assert!(matches!(
        hello.encode_frame_version(2, 1),
        Err(WireError::UnsupportedVersion(2))
    ));
    assert!(matches!(
        hello.encode_frame_version(VOLUME_PROTO_VERSION + 1, 1),
        Err(WireError::UnsupportedVersion(v)) if v == VOLUME_PROTO_VERSION + 1
    ));

    // Frame header decoder rejects version 0, legacy versions, version N+1, and bad magic cleanly.
    let valid_hdr = VolumeFrameHeader {
        version: VOLUME_PROTO_VERSION,
        msg_type: 1,
        payload_len: 4,
        correlation_id: 99,
    }
    .encode();
    assert_eq!(
        VolumeFrameHeader::decode(&valid_hdr).unwrap().version,
        VOLUME_PROTO_VERSION
    );

    let mut v0_hdr = valid_hdr;
    v0_hdr[4..6].copy_from_slice(&0u16.to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v0_hdr),
        Err(WireError::UnsupportedVersion(0))
    ));

    let mut v1_hdr = valid_hdr;
    v1_hdr[4..6].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v1_hdr),
        Err(WireError::UnsupportedVersion(1))
    ));

    let mut v2_hdr = valid_hdr;
    v2_hdr[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v2_hdr),
        Err(WireError::UnsupportedVersion(2))
    ));

    let mut v3_hdr = valid_hdr;
    v3_hdr[4..6].copy_from_slice(&3u16.to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v3_hdr),
        Err(WireError::UnsupportedVersion(3))
    ));

    let mut v4_hdr = valid_hdr;
    v4_hdr[4..6].copy_from_slice(&4u16.to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v4_hdr),
        Err(WireError::UnsupportedVersion(4))
    ));

    let mut v5_hdr = valid_hdr;
    v5_hdr[4..6].copy_from_slice(&5u16.to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v5_hdr),
        Err(WireError::UnsupportedVersion(5))
    ));

    let mut v_future_hdr = valid_hdr;
    v_future_hdr[4..6].copy_from_slice(&(VOLUME_PROTO_VERSION + 1).to_le_bytes());
    assert!(matches!(
        VolumeFrameHeader::decode(&v_future_hdr),
        Err(WireError::UnsupportedVersion(v)) if v == VOLUME_PROTO_VERSION + 1
    ));

    let mut bad_magic = valid_hdr;
    bad_magic[0..4].copy_from_slice(b"NOPE");
    assert!(matches!(
        VolumeFrameHeader::decode(&bad_magic),
        Err(WireError::InvalidMagic(_))
    ));
}

#[test]
fn rvvm_live_server_negotiation_rejects_incompatible_versions_and_stays_healthy() {
    let tmp = TempDir::new("live-server");
    let store = Arc::new(LocalDirStore::open(tmp.0.join("blobs")).expect("open blob store"));
    let log = Arc::new(LocalWalVolumeLog::open(tmp.0.join("wal")).expect("open wal"));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let svc = Arc::new(
        VolumeService::open(store, log, clock, None, VolumeServiceConfig::default())
            .expect("open volume service"),
    );

    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind volume server")
        .spawn();
    let BoundAddress::Tcp(addr) = *server.bound_addr() else {
        panic!("expected TCP bound address");
    };

    // 1. Current-version handshake succeeds cleanly.
    let mut client1 = VolumeClient::connect_tcp(addr).expect("connect valid client");
    assert_eq!(
        client1.handshake().expect("handshake"),
        VOLUME_PROTO_VERSION
    );

    // 2. Incompatible Hello version ranges (ancient 0, legacy versions, and future N+1) return explicit error code 24.
    for (min_v, max_v, corr_id) in [
        (0u16, 0u16, 10u64),
        (1u16, 1u16, 13u64),
        (2u16, 2u16, 14u64),
        (3u16, 3u16, 17u64),
        (4u16, 4u16, 18u64),
        (5u16, 5u16, 19u64),
        (VOLUME_PROTO_VERSION + 1, VOLUME_PROTO_VERSION + 2, 11u64),
        (6u16, 5u16, 12u64),
    ] {
        let mut raw = TcpStream::connect(addr).expect("connect raw tcp");
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        raw.set_write_timeout(Some(Duration::from_secs(5))).unwrap();

        VolumeMessage::Hello {
            min_version: min_v,
            max_version: max_v,
        }
        .write_to(&mut raw, corr_id)
        .expect("write bad hello");

        let (hdr, msg) = VolumeMessage::read_from(&mut raw)
            .expect("read error response")
            .expect("expected error frame");
        assert_eq!(hdr.correlation_id, corr_id);
        match msg {
            VolumeMessage::Response(Err(err)) => {
                assert_eq!(
                    err.code, 24,
                    "expected unsupported-version wire code 24, got {err:?}"
                );
            }
            other => panic!("expected error response for [{min_v}..={max_v}], got {other:?}"),
        }
    }

    // 3. Raw frame with unsupported header version (0, legacy versions, and N+1) is rejected without crashing server.
    for bad_ver in [0u16, 1u16, 2u16, 3u16, 4u16, 5u16, VOLUME_PROTO_VERSION + 1] {
        let mut raw = TcpStream::connect(addr).expect("connect raw tcp");
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut frame = [0u8; VolumeFrameHeader::WIRE_LEN + 4];
        frame[0..4].copy_from_slice(&VOLUME_FRAME_MAGIC);
        frame[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        frame[6..8].copy_from_slice(&1u16.to_le_bytes()); // MSG_HELLO
        frame[8..12].copy_from_slice(&4u32.to_le_bytes()); // payload_len
        frame[12..20].copy_from_slice(&42u64.to_le_bytes()); // correlation_id
        frame[20..22].copy_from_slice(&bad_ver.to_le_bytes());
        frame[22..24].copy_from_slice(&bad_ver.to_le_bytes());
        raw.write_all(&frame).expect("write bad version header");
        // Server closes the malformed connection cleanly (EOF or connection reset).
        let res = VolumeMessage::read_from(&mut raw);
        assert!(
            matches!(res, Ok(None) | Err(_)),
            "expected clean rejection for header version {bad_ver}, got {res:?}"
        );
    }

    // 4. Subsequent valid N=1 client connects, handshakes, creates a volume, and queries it.
    let mut client2 = VolumeClient::connect_tcp(addr).expect("connect subsequent valid client");
    assert_eq!(
        client2.handshake().expect("handshake"),
        VOLUME_PROTO_VERSION
    );
    let created = client2
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: 9001,
                config: VolumeConfig::default(),
            },
        )
        .expect("create volume after version-rejection traffic");
    assert!(matches!(
        created,
        VolumeResponse::VolumeCreated {
            volume_id: 9001,
            ..
        }
    ));

    let info = client2
        .call(0, 2, VolumeRequest::GetVolumeInfo { volume_id: 9001 })
        .expect("get volume info");
    assert!(matches!(
        info,
        VolumeResponse::VolumeInfo {
            volume_id: 9001,
            ..
        }
    ));

    server.shutdown();
}

#[test]
fn client_rejects_hello_ack_outside_offered_range() {
    for selected in [MIN_VOLUME_PROTO_VERSION - 1, VOLUME_PROTO_VERSION + 1] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (hdr, hello) = VolumeMessage::read_from(&mut stream).unwrap().unwrap();
            assert_eq!(
                hello,
                VolumeMessage::Hello {
                    min_version: MIN_VOLUME_PROTO_VERSION,
                    max_version: VOLUME_PROTO_VERSION
                }
            );
            VolumeMessage::HelloAck {
                negotiated_version: selected,
            }
            .write_to(&mut stream, hdr.correlation_id)
            .unwrap();
        });
        let result = VolumeClient::connect_tcp(addr).unwrap().handshake();
        peer.join().unwrap();
        assert!(
            matches!(result, Err(rvisor_infra_volume::VolumeError::Wire(WireError::UnsupportedVersion(v))) if v == selected),
            "{result:?}"
        );
    }
}
