#![forbid(unsafe_code)]

//! What the per-sender subkey costs the inter-region relay: sealing and opening one frame
//! under the regional key with the former 16-byte prefix ("flat", written out here) against
//! the per-sender subkey with the 26-byte prefix, the derivation alone and with a first open,
//! and `EdgeRouter::handle_inter_region_frame` for a known sender and for a sender's first
//! frame. One thread, no sockets, trials interleaved.
//!
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench relay_envelope
//! ```

use std::hint::black_box;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Instant;

use rvisor_infra_edge::crypto::{aead_open_in_place, aead_seal_in_place, derive_relay_subkey};
use rvisor_infra_edge::router::{
    EdgeRouter, EdgeRouterConfig, InMemoryDirectory, InterRegionAction, LookupResult,
    RemoteRegionPeer, RouteAction, SandboxLocation,
};
use rvisor_infra_edge::tunnel::{
    AEAD_ENVELOPE_OVERHEAD, AEAD_TAG_LEN, HairpinError, MAX_TUNNEL_PAYLOAD_LEN,
    RelayEnvelopePrefix, TunnelFlags, TunnelHeader, TunnelMessageType, open_hairpin_frame,
    seal_hairpin_frame,
};
use rvisor_protocol::{JobId, PlacementEpoch, WireError};

const REGIONAL_KEY: [u8; 32] = [0x71; 32];
const DST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 90);
const JOB: JobId = JobId::new(7, 707);
const FRAMES: usize = 2048;
const TRIALS: usize = 8;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct FlatPrefix {
    key_id: u16,
    nonce_salt: u32,
    seq: u64,
}

impl FlatPrefix {
    const WIRE_LEN: usize = 16;

    #[inline]
    const fn nonce(&self) -> [u8; 12] {
        let s = self.nonce_salt.to_le_bytes();
        let q = self.seq.to_le_bytes();
        [
            s[0], s[1], s[2], s[3], q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7],
        ]
    }

    fn encode(&self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..2].copy_from_slice(&self.key_id.to_le_bytes());
        // 2..4 reserved = 0
        out[4..8].copy_from_slice(&self.nonce_salt.to_le_bytes());
        out[8..16].copy_from_slice(&self.seq.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8], version: u8) -> Result<Self, WireError> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(WireError::BufferTooShort {
                expected: Self::WIRE_LEN,
                actual: bytes.len(),
            });
        }
        if version >= 2 && bytes[2..4] != [0, 0] {
            return Err(WireError::NonZeroReserved("aead_envelope.reserved"));
        }
        let key_id = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let nonce_salt = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let seq = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        Ok(Self {
            key_id,
            nonce_salt,
            seq,
        })
    }
}

fn flat_seal(
    header: &TunnelHeader,
    key: &[u8; 32],
    prefix: FlatPrefix,
    plaintext: &[u8],
) -> Result<Vec<u8>, HairpinError> {
    if plaintext.len() > MAX_TUNNEL_PAYLOAD_LEN {
        return Err(HairpinError::Wire(WireError::FrameTooLarge {
            len: plaintext.len().min(u32::MAX as usize) as u32,
            max: MAX_TUNNEL_PAYLOAD_LEN as u32,
        }));
    }
    let mut hdr = *header;
    hdr.msg_type = TunnelMessageType::HairpinEncap;
    hdr.flags = hdr
        .flags
        .without(TunnelFlags::AUTHENTICATED)
        .union(TunnelFlags::ENCRYPTED);
    hdr.payload_len = plaintext.len() as u32;
    let raw_hdr = hdr.encode()?;

    let raw_prefix = prefix.encode();
    let nonce = prefix.nonce();

    let aad_len = TunnelHeader::WIRE_LEN + FlatPrefix::WIRE_LEN;
    let mut out = Vec::with_capacity(aad_len + plaintext.len() + AEAD_TAG_LEN);
    out.extend_from_slice(&raw_hdr);
    out.extend_from_slice(&raw_prefix);
    out.extend_from_slice(plaintext);

    let (aad, ct) = out.split_at_mut(aad_len);
    let tag = aead_seal_in_place(key, &nonce, aad, ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct FlatMeta {
    header: TunnelHeader,
    key_id: u16,
    nonce_salt: u32,
    seq: u64,
}

impl FlatMeta {
    #[inline]
    const fn prefix(&self) -> FlatPrefix {
        FlatPrefix {
            key_id: self.key_id,
            nonce_salt: self.nonce_salt,
            seq: self.seq,
        }
    }
}

fn flat_peek(frame: &[u8]) -> Result<FlatMeta, HairpinError> {
    let header = TunnelHeader::decode(frame)?;
    if header.msg_type != TunnelMessageType::HairpinEncap {
        return Err(HairpinError::WrongMessageType);
    }
    if header.flags.contains(TunnelFlags::AUTHENTICATED) {
        return Err(HairpinError::ConflictingCryptoFlags);
    }
    if !header.flags.contains(TunnelFlags::ENCRYPTED) {
        return Err(HairpinError::MissingEncryptedFlag);
    }
    let aad_len = TunnelHeader::WIRE_LEN + FlatPrefix::WIRE_LEN;
    let expected_total = aad_len + (header.payload_len as usize) + AEAD_TAG_LEN;
    if frame.len() < expected_total {
        return Err(HairpinError::Wire(WireError::BufferTooShort {
            expected: expected_total,
            actual: frame.len(),
        }));
    }
    if frame.len() > expected_total {
        return Err(HairpinError::Wire(WireError::TrailingBytes(
            frame.len() - expected_total,
        )));
    }
    let prefix = FlatPrefix::decode(&frame[TunnelHeader::WIRE_LEN..aad_len], header.version)?;
    Ok(FlatMeta {
        header,
        key_id: prefix.key_id,
        nonce_salt: prefix.nonce_salt,
        seq: prefix.seq,
    })
}

fn flat_open(frame: &[u8], key: &[u8; 32]) -> Result<(FlatMeta, Vec<u8>), HairpinError> {
    let meta = flat_peek(frame)?;
    let aad_len = TunnelHeader::WIRE_LEN + FlatPrefix::WIRE_LEN;
    let plaintext_len = meta.header.payload_len as usize;
    let tag_start = aad_len + plaintext_len;
    let total_len = tag_start + AEAD_TAG_LEN;

    let aad = &frame[..aad_len];
    let mut plaintext = frame[aad_len..tag_start].to_vec();
    let tag: [u8; AEAD_TAG_LEN] = frame[tag_start..total_len].try_into().unwrap();
    let nonce = meta.prefix().nonce();

    aead_open_in_place(key, &nonce, aad, &mut plaintext, &tag)?;
    Ok((meta, plaintext))
}

fn router(local: u16, dir: &Arc<InMemoryDirectory>) -> EdgeRouter {
    let mut router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: local,
            ..Default::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let reverse_key = [0x72; 32];
    let (tx_key, rx_key) = if local == 1 {
        (REGIONAL_KEY, reverse_key)
    } else {
        (reverse_key, REGIONAL_KEY)
    };
    router.add_remote_region_peer(RemoteRegionPeer {
        region_id: 3 - local,
        peer_edge_addr: "127.0.0.1:9".parse().unwrap(),
        key_id: 7,
        tx_key,
        rx_key,
    });
    router
}

fn route(tx: &mut EdgeRouter, packet: &[u8], now: Instant) -> Vec<u8> {
    let RouteAction::HairpinToRegion { frame, .. } = tx.route_internet_packet(packet, now) else {
        panic!("expected edge relay");
    };
    frame
}

fn ns_per_frame(mut f: impl FnMut(usize)) -> f64 {
    let start = Instant::now();
    for i in 0..FRAMES {
        f(i);
    }
    start.elapsed().as_secs_f64() * 1e9 / FRAMES as f64
}

// Construct and route every input outside the receive timing. Warm both routing
// directories; only the known-sender case reuses the priming sender.
fn router_open(packet: &[u8], fresh: bool) -> f64 {
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    dir.set_dedicated_ip(IpAddr::V4(DST), LookupResult::Found(JOB));
    dir.set_location(
        JOB,
        LookupResult::Found(SandboxLocation {
            job_id: JOB,
            worker_id: 200,
            worker_addr: "127.0.0.1:9".parse().unwrap(),
            epoch: PlacementEpoch(11),
            network_id: 555,
            region_id: 2,
        }),
    );
    let now = Instant::now();
    let mut rx = router(2, &dir);
    let mut tx = router(1, &dir);
    let prime = route(&mut tx, packet, now);
    assert!(matches!(
        rx.handle_inter_region_frame(&prime, now),
        InterRegionAction::ForwardToWorker { .. }
    ));
    let frames: Vec<_> = (0..FRAMES)
        .map(|_| {
            if fresh {
                tx = router(1, &dir);
            }
            route(&mut tx, packet, now)
        })
        .collect();
    ns_per_frame(|i| {
        assert!(matches!(
            black_box(rx.handle_inter_region_frame(black_box(&frames[i]), now)),
            InterRegionAction::ForwardToWorker { .. }
        ));
    })
}

const CASES: [&str; 8] = [
    "flat seal",
    "flat open",
    "subkey seal",
    "subkey open",
    "derive",
    "derive + open",
    "router known",
    "router first",
];

fn run(size: usize, trial: usize, case: usize, packet: &[u8]) -> f64 {
    let header = TunnelHeader::data(
        JOB,
        555,
        PlacementEpoch(11),
        1,
        2,
        TunnelFlags::HAIRPIN_RETURN,
        0,
    );
    let base = (((size * TRIALS + trial) * CASES.len() + case) * FRAMES) as u64;
    let prefix = RelayEnvelopePrefix {
        key_id: 7,
        sender: [0x31; 16],
        seq: base,
    };
    let flat_prefix = FlatPrefix {
        key_id: prefix.key_id,
        nonce_salt: 123,
        seq: base,
    };
    let derive = |sender: &[u8; 16]| {
        derive_relay_subkey(black_box(&REGIONAL_KEY), 1, 2, 7, black_box(sender))
    };
    let subkey = derive(&prefix.sender);
    match case {
        0 => ns_per_frame(|i| {
            let p = FlatPrefix {
                seq: base + i as u64,
                ..flat_prefix
            };
            black_box(
                flat_seal(
                    black_box(&header),
                    black_box(&REGIONAL_KEY),
                    black_box(p),
                    black_box(packet),
                )
                .unwrap(),
            );
        }),
        1 => {
            let frame = flat_seal(&header, &REGIONAL_KEY, flat_prefix, packet).unwrap();
            ns_per_frame(|_| {
                black_box(flat_open(black_box(&frame), black_box(&REGIONAL_KEY)).unwrap());
            })
        }
        2 => ns_per_frame(|i| {
            let p = RelayEnvelopePrefix {
                seq: base + i as u64,
                ..prefix
            };
            black_box(
                seal_hairpin_frame(
                    black_box(&header),
                    black_box(&subkey),
                    black_box(p),
                    black_box(packet),
                )
                .unwrap(),
            );
        }),
        3 => {
            let frame = seal_hairpin_frame(&header, &subkey, prefix, packet).unwrap();
            ns_per_frame(|_| {
                black_box(open_hairpin_frame(black_box(&frame), black_box(&subkey)).unwrap());
            })
        }
        4 => ns_per_frame(|i| {
            black_box(derive(&((base as u128) + i as u128).to_le_bytes()));
        }),
        5 => {
            let frames: Vec<_> = (0..FRAMES)
                .map(|i| {
                    let sender = ((base as u128) + i as u128).to_le_bytes();
                    let frame = seal_hairpin_frame(
                        &header,
                        &derive(&sender),
                        RelayEnvelopePrefix { sender, ..prefix },
                        packet,
                    )
                    .unwrap();
                    (sender, frame)
                })
                .collect();
            ns_per_frame(|i| {
                let (sender, frame) = black_box(&frames[i]);
                black_box(open_hairpin_frame(frame, &derive(sender)).unwrap());
            })
        }
        6 => router_open(packet, false),
        7 => router_open(packet, true),
        _ => unreachable!(),
    }
}

fn main() {
    println!(
        "envelope overhead (bytes beyond header): flat={} subkey={}",
        FlatPrefix::WIRE_LEN + AEAD_TAG_LEN,
        AEAD_ENVELOPE_OVERHEAD
    );
    println!("{TRIALS} interleaved trials, {FRAMES} frames/trial; ns/frame median [min, max]");
    for size in [64usize, 1352] {
        let mut packet = vec![0; size];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&(size as u16).to_be_bytes());
        packet[9] = 17;
        packet[12..16].copy_from_slice(&[203, 0, 113, 1]);
        packet[16..20].copy_from_slice(&DST.octets());
        packet[24..26].copy_from_slice(&((size - 20) as u16).to_be_bytes());
        let mut times = [[0.; CASES.len()]; TRIALS];
        for (trial, row) in times.iter_mut().enumerate() {
            for step in 0..CASES.len() {
                let case = (step + trial) % CASES.len();
                row[case] = run(size, trial, case, &packet);
            }
        }
        for (column, case) in CASES.iter().enumerate() {
            let mut samples = times.map(|row| row[column]);
            samples.sort_by(f64::total_cmp);
            let median = (samples[TRIALS / 2 - 1] + samples[TRIALS / 2]) / 2.;
            println!(
                "{size:4} B  {case:<13} {median:8.1} [{:.1}, {:.1}]",
                samples[0],
                samples[TRIALS - 1]
            );
        }
    }
}
