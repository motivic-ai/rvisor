use super::*;

fn hex(s: &str) -> Vec<u8> {
    let filtered: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect();
    rvisor_common::hex::decode(&filtered).unwrap()
}

#[test]
fn relay_hkdf_rfc5869_case_1() {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &hex("000102030405060708090a0b0c"));
    let mut out = [0; 32];
    salt.extract(&[0x0b; 22])
        .expand(&[&hex("f0f1f2f3f4f5f6f7f8f9")], hkdf::HKDF_SHA256)
        .unwrap()
        .fill(&mut out)
        .unwrap();
    assert_eq!(
        out.as_slice(),
        hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf")
    );
}

#[test]
fn relay_subkey_fixed_vector() {
    let sender = std::array::from_fn(|i| i as u8);
    let prk = hmac_sha256_parts(b"rvisor edge relay v1", &[&[0x42; 32]]);
    let block = hmac_sha256_parts(
        &prk,
        &[
            b"sender subkey",
            &[0x34, 0x12, 0x78, 0x56, 0xbc, 0x9a],
            &sender,
            &[1],
        ],
    );
    assert_eq!(
        block.as_slice(),
        hex("27cb8a46b990a11cf420edad905bdb0e406ee6fc388db274f7dcbd99d6967a70")
    );
    assert_eq!(
        derive_relay_subkey(&[0x42; 32], 0x1234, 0x5678, 0x9abc, &sender).0,
        block
    );
}

#[test]
fn relay_subkey_binds_every_input() {
    let derive = derive_relay_subkey;
    let base = derive(&[1; 32], 2, 3, 4, &[5; 16]);
    for other in [
        derive(&[0; 32], 2, 3, 4, &[5; 16]),
        derive(&[1; 32], 3, 3, 4, &[5; 16]),
        derive(&[1; 32], 2, 2, 4, &[5; 16]),
        derive(&[1; 32], 2, 3, 5, &[5; 16]),
        derive(&[1; 32], 2, 3, 4, &[4; 16]),
    ] {
        assert!(other != base);
    }
}

#[test]
fn sha256_fips_180_4_vectors() {
    assert_eq!(
        sha256(b"").as_slice(),
        hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").as_slice()
    );
    assert_eq!(
        sha256(b"abc").as_slice(),
        hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").as_slice()
    );
    assert_eq!(
        sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").as_slice(),
        hex("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1").as_slice()
    );
}

#[test]
fn hmac_sha256_rfc4231_vectors() {
    // RFC 4231 Test Case 1
    let key1 = [0x0bu8; 20];
    let mac1 = hmac_sha256(&key1, b"Hi There");
    assert_eq!(
        mac1.as_slice(),
        hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
    );

    // RFC 4231 Test Case 2
    let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        mac2.as_slice(),
        hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
    );

    // RFC 4231 Test Case 3
    let key3 = [0xaau8; 20];
    let data3 = [0xddu8; 50];
    let mac3 = hmac_sha256(&key3, &data3);
    assert_eq!(
        mac3.as_slice(),
        hex("773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe").as_slice()
    );

    // RFC 4231 Test Case 6 (key longer than block size 64: 131 bytes of 0xaa)
    let key6 = [0xaau8; 131];
    let mac6 = hmac_sha256(
        &key6,
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    assert_eq!(
        mac6.as_slice(),
        hex("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
    );
}

#[test]
fn aead_chacha20_poly1305_rfc8439_section_2_8_2_vector() {
    let key: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
        .try_into()
        .unwrap();
    let nonce: [u8; 12] = hex("070000004041424344454647").try_into().unwrap();
    let aad = hex("50515253c0c1c2c3c4c5c6c7");
    let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

    let mut buf = plaintext.to_vec();
    let tag = aead_seal_in_place(&key, &nonce, &aad, &mut buf);

    let expected_ct = hex("d31a8d34648e60db7b86afbc53ef7ec2\
         a4aded51296e08fea9e2b5a736ee62d6\
         3dbea45e8ca9671282fafb69da92728b\
         1a71de0a9e060b2905d6a5b67ecd3b36\
         92ddbd7f2d778b8c9803aee328091b58\
         fab324e4fad675945585808b4831d7bc\
         3ff4def08e4b7a9de576d26586cec64b\
         6116");
    let expected_tag = hex("1ae10b594f09e26a7e902ecbd0600691");
    assert_eq!(buf, expected_ct);
    assert_eq!(tag.as_slice(), expected_tag.as_slice());

    // Valid open recovers plaintext.
    aead_open_in_place(&key, &nonce, &aad, &mut buf, &tag).unwrap();
    assert_eq!(buf.as_slice(), plaintext.as_slice());

    // Tampering with ciphertext, AAD, or tag fails authentication and leaves buf untouched.
    let mut tampered = expected_ct.clone();
    tampered[5] ^= 0x01;
    let orig = tampered.clone();
    assert_eq!(
        aead_open_in_place(&key, &nonce, &aad, &mut tampered, &tag),
        Err(CryptoError::AuthenticationFailed)
    );
    assert_eq!(tampered, orig);

    let mut bad_aad = aad.clone();
    bad_aad[0] ^= 0x80;
    let mut ct_copy = expected_ct.clone();
    assert_eq!(
        aead_open_in_place(&key, &nonce, &bad_aad, &mut ct_copy, &tag),
        Err(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn replay_window_handles_reordering_and_rejects_duplicates() {
    let mut w = ReplayWindow::new();
    assert!(w.accept(10));
    assert!(!w.accept(10)); // duplicate
    assert!(w.accept(5)); // out-of-order within window
    assert!(!w.accept(5)); // duplicate
    assert!(w.accept(200)); // jump forward
    assert!(!w.accept(72)); // 200 - 72 == 128 -> outside window
    assert!(w.accept(73)); // 200 - 73 == 127 -> inside window
    assert!(!w.accept(73));
}

#[test]
fn ct_eq_checks_length_and_contents() {
    assert!(ct_eq(b"secret", b"secret"));
    assert!(!ct_eq(b"secret", b"secreT"));
    assert!(!ct_eq(b"secret", b"secret!"));
    assert!(ct_eq(b"", b""));
}
