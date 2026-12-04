use super::*;

#[test]
fn derive_tunnel_token_matches_golden_vectors_and_varies_by_inputs() {
    let key_bytes = b"0123456789abcdef0123456789abcdef";
    let key_a = hmac::Key::new(hmac::HMAC_SHA256, key_bytes);
    let key_b = hmac::Key::new(hmac::HMAC_SHA256, b"fedcba9876543210fedcba9876543210");
    let tid: [u8; 16] = [
        0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff,
    ];

    let (id1, tok1) = derive_tunnel_token(&key_a, &tid, 1);
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_TOK, &id1).is_ok(),
        "expected canonical tok-* id, got {id1}"
    );
    assert_eq!(
        tok1,
        format!("rvst_{id1}.547b780734dee3d26018f5d627107c7eb73c588d5aa7723c2d9845d1082b2aa8")
    );

    // Two separately constructed keys from the same key material derive byte-identical tokens.
    let key_a2 = hmac::Key::new(hmac::HMAC_SHA256, key_bytes);
    assert_eq!(
        derive_tunnel_token(&key_a2, &tid, 1),
        (id1.clone(), tok1.clone())
    );

    let (id2, tok2) = derive_tunnel_token(&key_a, &tid, 2);
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_TOK, &id2).is_ok(),
        "expected canonical tok-* id, got {id2}"
    );
    assert_ne!(id2, id1);
    assert_eq!(
        tok2,
        format!("rvst_{id2}.5cbf011259fd9f1785ce86dd01b146ed770f403328578f7a8e90ef7198fc8d22")
    );

    let tunnel_id_str = format_tunnel_id(&tid);
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_TUNNEL, &tunnel_id_str)
            .is_ok(),
        "expected canonical tunnel-* id, got {tunnel_id_str}"
    );

    let (_, tok_other_key) = derive_tunnel_token(&key_b, &tid, 1);
    assert_ne!(tok_other_key, tok1);

    let mut other_tid = tid;
    other_tid[15] ^= 0x01;
    let (_, tok_other_id) = derive_tunnel_token(&key_a, &other_tid, 1);
    assert_ne!(tok_other_id, tok1);
}
