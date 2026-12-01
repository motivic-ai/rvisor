#![forbid(unsafe_code)]

//! Golden wire vector checks for `NetPolicySpec` v1 (`tests/vectors/net_policy_spec_v1.txt`).

use std::collections::HashSet;

use rvisor_worker_switch::NetPolicySpec;

const VECTORS: &str = include_str!("vectors/net_policy_spec_v1.txt");

fn decode_hex(hex: &str, lineno: usize) -> Vec<u8> {
    let (chunks, rem) = hex.as_bytes().as_chunks::<2>();
    assert!(
        rem.is_empty(),
        "line {lineno}: odd-length hex string ({} chars)",
        hex.len()
    );
    let mut out = Vec::with_capacity(chunks.len());
    for pair in chunks {
        assert!(
            pair.iter().all(u8::is_ascii_hexdigit),
            "line {lineno}: non-hex byte in `{}`",
            String::from_utf8_lossy(pair)
        );
        let s = std::str::from_utf8(pair)
            .unwrap_or_else(|_| panic!("line {lineno}: non-UTF-8 hex pair"));
        let byte = u8::from_str_radix(s, 16)
            .unwrap_or_else(|e| panic!("line {lineno}: invalid hex `{s}`: {e}"));
        out.push(byte);
    }
    out
}

#[test]
fn net_policy_spec_v1_golden_vectors() {
    let mut accept_count = 0usize;
    let mut reject_count = 0usize;
    let mut reject_variants = HashSet::new();

    for (idx, raw_line) in VECTORS.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("accept") => {
                let hex = parts
                    .next()
                    .unwrap_or_else(|| panic!("line {lineno}: missing hex payload"));
                assert!(
                    parts.next().is_none(),
                    "line {lineno}: unexpected extra tokens on accept line"
                );
                let bytes = decode_hex(hex, lineno);
                let decoded = NetPolicySpec::decode(&bytes)
                    .unwrap_or_else(|e| panic!("line {lineno}: expected accept, got {e:?}"));
                let reencoded = decoded
                    .encode()
                    .unwrap_or_else(|e| panic!("line {lineno}: re-encode failed: {e:?}"));
                assert_eq!(reencoded, bytes, "line {lineno}: encode(decode(b)) != b");
                accept_count += 1;
            }
            Some("reject") => {
                let expected_variant = parts
                    .next()
                    .unwrap_or_else(|| panic!("line {lineno}: missing error variant name"));
                let hex = parts
                    .next()
                    .unwrap_or_else(|| panic!("line {lineno}: missing hex payload"));
                assert!(
                    parts.next().is_none(),
                    "line {lineno}: unexpected extra tokens on reject line"
                );
                let bytes = decode_hex(hex, lineno);
                let err = match NetPolicySpec::decode(&bytes) {
                    Err(e) => e,
                    Ok(spec) => panic!(
                        "line {lineno}: expected reject `{expected_variant}`, but decoded {spec:?}"
                    ),
                };
                let debug = format!("{err:?}");
                assert!(
                    debug.starts_with(expected_variant),
                    "line {lineno}: expected error starting with `{expected_variant}`, got `{debug}`"
                );
                let next_char = debug[expected_variant.len()..].chars().next();
                assert!(
                    matches!(next_char, None | Some('(' | ' ' | '{')),
                    "line {lineno}: `{debug}` is not variant `{expected_variant}`"
                );
                reject_variants.insert(expected_variant);
                reject_count += 1;
            }
            other => panic!("line {lineno}: unknown vector directive `{other:?}`"),
        }
    }

    assert_eq!(
        accept_count, 10,
        "expected exactly 10 accept vectors, found {accept_count}"
    );
    assert_eq!(
        reject_count, 23,
        "expected exactly 23 reject vectors, found {reject_count}"
    );
    assert_eq!(
        reject_variants.len(),
        20,
        "expected exactly 20 distinct reject variants, found {}",
        reject_variants.len()
    );
}
