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
    AEAD_ENVELOPE_OVERHEAD, AEAD_TAG_LEN, RelayEnvelopePrefix, TunnelFlags, TunnelHeader,
    TunnelMessageType, open_hairpin_frame, seal_hairpin_frame,
};
use rvisor_protocol::{JobId, PlacementEpoch};

const FLAT_PREFIX_LEN: usize = 16;
const FLAT_AAD_LEN: usize = TunnelHeader::WIRE_LEN + FLAT_PREFIX_LEN;
const REGIONAL_KEY: [u8; 32] = [0x71; 32];
const DST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 90);
const JOB: JobId = JobId::new(7, 707);
const FRAMES: usize = 2048;
const TRIALS: usize = 8;

fn flat_seal(header: &TunnelHeader, seq: u64, packet: &[u8]) -> Vec<u8> {
    let mut prefix = [0; FLAT_PREFIX_LEN];
    prefix[..2].copy_from_slice(&7u16.to_le_bytes());
    prefix[4..8].copy_from_slice(&123u32.to_le_bytes());
    prefix[8..].copy_from_slice(&seq.to_le_bytes());
    let mut frame = Vec::with_capacity(FLAT_AAD_LEN + packet.len() + AEAD_TAG_LEN);
    frame.extend_from_slice(&header.encode().unwrap());
    frame.extend_from_slice(&prefix);
    frame.extend_from_slice(packet);
    let (aad, ciphertext) = frame.split_at_mut(FLAT_AAD_LEN);
    let tag = aead_seal_in_place(
        &REGIONAL_KEY,
        prefix[4..].try_into().unwrap(),
        aad,
        ciphertext,
    );
    frame.extend_from_slice(&tag);
    frame
}

fn flat_open(frame: &[u8]) -> Vec<u8> {
    let header = TunnelHeader::decode(frame).unwrap();
    assert_eq!(header.msg_type, TunnelMessageType::HairpinEncap);
    assert!(header.flags.contains(TunnelFlags::ENCRYPTED));
    assert!(!header.flags.contains(TunnelFlags::AUTHENTICATED));
    assert_eq!(
        frame.len(),
        FLAT_AAD_LEN + header.payload_len as usize + AEAD_TAG_LEN
    );
    let (aad, body) = frame.split_at(FLAT_AAD_LEN);
    let prefix = &aad[TunnelHeader::WIRE_LEN..];
    assert_eq!(&prefix[2..4], &[0; 2]);
    let (ciphertext, tag) = body.split_at(header.payload_len as usize);
    let mut plaintext = ciphertext.to_vec();
    aead_open_in_place(
        &REGIONAL_KEY,
        prefix[4..].try_into().unwrap(),
        aad,
        &mut plaintext,
        tag.try_into().unwrap(),
    )
    .unwrap();
    plaintext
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
    let mut header = TunnelHeader::data(
        JOB,
        555,
        PlacementEpoch(11),
        1,
        2,
        TunnelFlags::HAIRPIN_RETURN.union(TunnelFlags::ENCRYPTED),
        size as u32,
    );
    header.msg_type = TunnelMessageType::HairpinEncap;
    let base = (((size * TRIALS + trial) * CASES.len() + case) * FRAMES) as u64;
    let prefix = RelayEnvelopePrefix {
        key_id: 7,
        sender: [0x31; 16],
        seq: base,
    };
    let derive = |sender: &[u8; 16]| {
        derive_relay_subkey(black_box(&REGIONAL_KEY), 1, 2, 7, black_box(sender))
    };
    let subkey = derive(&prefix.sender);
    match case {
        0 => ns_per_frame(|i| {
            black_box(flat_seal(&header, base + i as u64, black_box(packet)));
        }),
        1 => {
            let frame = flat_seal(&header, base, packet);
            ns_per_frame(|_| {
                black_box(flat_open(black_box(&frame)));
            })
        }
        2 => ns_per_frame(|i| {
            let p = RelayEnvelopePrefix {
                seq: base + i as u64,
                ..prefix
            };
            black_box(seal_hairpin_frame(&header, &subkey, p, black_box(packet)).unwrap());
        }),
        3 => {
            let frame = seal_hairpin_frame(&header, &subkey, prefix, packet).unwrap();
            ns_per_frame(|_| {
                black_box(open_hairpin_frame(black_box(&frame), &subkey).unwrap());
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
        FLAT_PREFIX_LEN + AEAD_TAG_LEN,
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
