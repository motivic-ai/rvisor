#![forbid(unsafe_code)]

//! Per-segment cost of authenticating an intra-region `RVTN` v2 tunnel datagram:
//! encode (`TunnelHeader || payload || tag`) on the sender plus verify and payload copy on
//! the receiver, single thread, for every candidate MAC in the same run.
//!
//! Run in release mode:
//! ```sh
//! cargo bench -p rvisor-worker-switch --bench tunnel_mac_bench
//! ```

use std::hint::black_box;
use std::time::{Duration, Instant};

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::hmac;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    NonceGenerator, Sha256, TunnelCrypto, TunnelFlags, TunnelHeader, ct_eq, decode_tunnel_datagram,
    encode_tunnel_datagram,
};

const ROUNDS: usize = 5;
const TARGET: Duration = Duration::from_millis(60);
const SEGMENT: usize = 1500;
const SUPER_FRAME: usize = 65_000;
const KEY: [u8; 32] = [0x5A; 32];

#[derive(Clone, Copy)]
enum Mac {
    CratePlain,
    CrateHmac,
    PureRustHmac,
    RingHmacPerPacketKey,
    RingHmac,
    Aes128GcmMacOnly,
    Aes128GcmEncrypt,
    ChaChaPolyMacOnly,
    ChaChaPolyEncrypt,
}

const MACS: [(Mac, &str); 9] = [
    (Mac::CratePlain, "crate path, no MAC (L3 baseline)"),
    (Mac::CrateHmac, "crate path, HMAC-SHA256 (shipped)"),
    (Mac::PureRustHmac, "pure-Rust HMAC-SHA256 (old)"),
    (Mac::RingHmacPerPacketKey, "ring::hmac, key per packet"),
    (Mac::RingHmac, "ring::hmac, cached key"),
    (Mac::Aes128GcmMacOnly, "ring AES-128-GCM, MAC only"),
    (Mac::Aes128GcmEncrypt, "ring AES-128-GCM, encrypt"),
    (Mac::ChaChaPolyMacOnly, "ring ChaCha20-Poly1305, MAC only"),
    (Mac::ChaChaPolyEncrypt, "ring ChaCha20-Poly1305, encrypt"),
];

#[derive(Clone, Copy)]
enum Shape {
    Segment,
    SuperFrame,
    Segmented,
}

const SHAPES: [(Shape, &str); 3] = [
    (Shape::Segment, "1 x 1,500 B"),
    (Shape::SuperFrame, "1 x 65,000 B"),
    (Shape::Segmented, "44 x <=1,500 B"),
];

struct Keys {
    crypto_plain: TunnelCrypto,
    crypto_hmac: TunnelCrypto,
    nonce_gen: NonceGenerator,
    ring_hmac: hmac::Key,
    aes: LessSafeKey,
    chacha: LessSafeKey,
    counter: u64,
}

fn pure_rust_hmac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    for part in parts {
        inner.update(part);
    }
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_hash);
    outer.finalize()
}

fn ring_hmac_parts(key: &hmac::Key, parts: &[&[u8]]) -> hmac::Tag {
    let mut ctx = hmac::Context::with_key(key);
    for part in parts {
        ctx.update(part);
    }
    ctx.sign()
}

fn header() -> TunnelHeader {
    TunnelHeader::data(
        JobId::new(3, 77),
        42,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::EGRESS_OUTBOUND,
        0,
    )
}

fn next_nonce(keys: &mut Keys) -> [u8; 12] {
    keys.counter += 1;
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&keys.counter.to_le_bytes());
    n
}

fn tagged(hdr: &[u8], payload: &[u8], tag_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(hdr.len() + payload.len() + tag_len);
    out.extend_from_slice(hdr);
    out.extend_from_slice(payload);
    out
}

fn seal_verify(mac: Mac, keys: &mut Keys, payload: &[u8]) -> Vec<u8> {
    let hdr = header();
    match mac {
        Mac::CratePlain | Mac::CrateHmac => {
            let crypto = if matches!(mac, Mac::CratePlain) {
                &keys.crypto_plain
            } else {
                &keys.crypto_hmac
            };
            let wire = encode_tunnel_datagram(hdr, payload, crypto, &keys.nonce_gen).unwrap();
            decode_tunnel_datagram(&wire, 1, crypto).unwrap().1
        }
        Mac::PureRustHmac => {
            let hdr_bytes = hdr.encode().unwrap();
            let mut out = tagged(&hdr_bytes, payload, 32);
            out.extend_from_slice(&pure_rust_hmac(&KEY, &[&hdr_bytes, payload]));
            let (body, tag) = out.split_at(out.len() - 32);
            let expected = pure_rust_hmac(&KEY, &[&body[..48], &body[48..]]);
            assert!(ct_eq(&expected, tag));
            body[48..].to_vec()
        }
        Mac::RingHmacPerPacketKey | Mac::RingHmac => {
            let per_packet;
            let key = if matches!(mac, Mac::RingHmacPerPacketKey) {
                per_packet = hmac::Key::new(hmac::HMAC_SHA256, &KEY);
                &per_packet
            } else {
                &keys.ring_hmac
            };
            let hdr_bytes = hdr.encode().unwrap();
            let mut out = tagged(&hdr_bytes, payload, 32);
            out.extend_from_slice(ring_hmac_parts(key, &[&hdr_bytes, payload]).as_ref());
            let (body, tag) = out.split_at(out.len() - 32);
            let expected = ring_hmac_parts(key, &[&body[..48], &body[48..]]);
            assert!(ct_eq(expected.as_ref(), tag));
            body[48..].to_vec()
        }
        Mac::Aes128GcmMacOnly | Mac::ChaChaPolyMacOnly => {
            let hdr_bytes = hdr.encode().unwrap();
            let mut out = tagged(&hdr_bytes, payload, 16);
            let nonce_bytes = next_nonce(keys);
            let key = if matches!(mac, Mac::Aes128GcmMacOnly) {
                &keys.aes
            } else {
                &keys.chacha
            };
            let tag = key
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce_bytes),
                    Aad::from(&out[..]),
                    &mut [],
                )
                .unwrap();
            out.extend_from_slice(tag.as_ref());
            let (body, tag) = out.split_at(out.len() - 16);
            let mut tag_copy: [u8; 16] = tag.try_into().unwrap();
            key.open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::from(body),
                &mut tag_copy,
            )
            .unwrap();
            body[48..].to_vec()
        }
        Mac::Aes128GcmEncrypt | Mac::ChaChaPolyEncrypt => {
            let hdr_bytes = hdr.encode().unwrap();
            let mut out = tagged(&hdr_bytes, payload, 16);
            let nonce_bytes = next_nonce(keys);
            let key = if matches!(mac, Mac::Aes128GcmEncrypt) {
                &keys.aes
            } else {
                &keys.chacha
            };
            let tag = key
                .seal_in_place_separate_tag(
                    Nonce::assume_unique_for_key(nonce_bytes),
                    Aad::from(hdr_bytes),
                    &mut out[48..],
                )
                .unwrap();
            out.extend_from_slice(tag.as_ref());
            let mut received = out[48..].to_vec();
            let plain_len = key
                .open_in_place(
                    Nonce::assume_unique_for_key(nonce_bytes),
                    Aad::from(&out[..48]),
                    &mut received,
                )
                .unwrap()
                .len();
            received.truncate(plain_len);
            received
        }
    }
}

fn run_shape(mac: Mac, shape: Shape, keys: &mut Keys, segment: &[u8], super_frame: &[u8]) {
    match shape {
        Shape::Segment => {
            black_box(seal_verify(mac, keys, black_box(segment)));
        }
        Shape::SuperFrame => {
            black_box(seal_verify(mac, keys, black_box(super_frame)));
        }
        Shape::Segmented => {
            for chunk in super_frame.chunks(SEGMENT) {
                black_box(seal_verify(mac, keys, black_box(chunk)));
            }
        }
    }
}

fn payload_bytes(shape: Shape) -> usize {
    match shape {
        Shape::Segment => SEGMENT,
        Shape::SuperFrame | Shape::Segmented => SUPER_FRAME,
    }
}

fn median_min_max(v: &mut [f64]) -> (f64, f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[v.len() / 2], v[0], v[v.len() - 1])
}

fn main() {
    let mut keys = Keys {
        crypto_plain: TunnelCrypto {
            inter_region_key: [0xA5; 32],
            inter_region_key_id: 0,
            intra_region_key: None,
        },
        crypto_hmac: TunnelCrypto {
            inter_region_key: [0xA5; 32],
            inter_region_key_id: 0,
            intra_region_key: Some(KEY),
        },
        nonce_gen: NonceGenerator::new(1, 0),
        ring_hmac: hmac::Key::new(hmac::HMAC_SHA256, &KEY),
        aes: LessSafeKey::new(UnboundKey::new(&aead::AES_128_GCM, &KEY[..16]).unwrap()),
        chacha: LessSafeKey::new(UnboundKey::new(&aead::CHACHA20_POLY1305, &KEY).unwrap()),
        counter: 0,
    };
    let super_frame: Vec<u8> = (0..SUPER_FRAME).map(|i| (i * 31 + 7) as u8).collect();
    let segment = super_frame[..SEGMENT].to_vec();

    let mut iters = [[0u64; SHAPES.len()]; MACS.len()];
    for (m, &(mac, _)) in MACS.iter().enumerate() {
        for (s, &(shape, _)) in SHAPES.iter().enumerate() {
            let start = Instant::now();
            let mut n = 0u64;
            while start.elapsed() < TARGET / 4 {
                run_shape(mac, shape, &mut keys, &segment, &super_frame);
                n += 1;
            }
            iters[m][s] = (n * 4).max(1);
        }
    }

    let mut ns = vec![vec![Vec::with_capacity(ROUNDS); SHAPES.len()]; MACS.len()];
    for round in 1..=ROUNDS {
        for (m, &(mac, name)) in MACS.iter().enumerate() {
            for (s, &(shape, shape_name)) in SHAPES.iter().enumerate() {
                let n = iters[m][s];
                let start = Instant::now();
                for _ in 0..n {
                    run_shape(mac, shape, &mut keys, &segment, &super_frame);
                }
                let per_op = start.elapsed().as_nanos() as f64 / n as f64;
                ns[m][s].push(per_op);
                println!(
                    "round {round} | {name:<34} | {shape_name:<12} | {per_op:>10.1} ns/op | {:>7.2} Gbps",
                    payload_bytes(shape) as f64 * 8.0 / per_op
                );
            }
        }
    }

    println!();
    println!(
        "=== Encode + verify, single thread, {ROUNDS} interleaved rounds: median [min-max] ns/op (payload Gbps at median) ==="
    );
    println!(
        "| MAC | {} | {} | {} |",
        SHAPES[0].1, SHAPES[1].1, SHAPES[2].1
    );
    println!("|---|---:|---:|---:|");
    for (m, &(_, name)) in MACS.iter().enumerate() {
        let cells: Vec<String> = SHAPES
            .iter()
            .enumerate()
            .map(|(s, &(shape, _))| {
                let (med, min, max) = median_min_max(&mut ns[m][s]);
                format!(
                    "{med:.1} [{min:.1}-{max:.1}] ({:.2} Gbps)",
                    payload_bytes(shape) as f64 * 8.0 / med
                )
            })
            .collect();
        println!("| {name} | {} | {} | {} |", cells[0], cells[1], cells[2]);
    }
}
