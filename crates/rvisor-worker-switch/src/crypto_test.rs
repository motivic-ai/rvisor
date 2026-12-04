use super::*;

#[test]
fn intra_region_mac_key_fixed_vector() {
    let tunnel_key = std::array::from_fn(|i| i as u8);
    assert_eq!(
        intra_region_mac_key(&tunnel_key),
        [
            0xbe, 0x8c, 0x3c, 0xbf, 0x86, 0x30, 0x33, 0xdb, 0x51, 0x64, 0x9b, 0x1f, 0xc8, 0x91,
            0xa1, 0x36, 0x4b, 0x13, 0x57, 0x52, 0x27, 0x81, 0xd5, 0xf1, 0x67, 0xfb, 0x63, 0xf1,
            0x9f, 0x45, 0xac, 0xfb
        ]
    );
}

fn hex_decode(s: &str) -> Vec<u8> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    rvisor_common::hex::decode(&clean).unwrap()
}

#[test]
fn fips_180_4_sha256_vectors() {
    assert_eq!(
        sha256(b"").as_slice(),
        hex_decode("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").as_slice()
    );
    assert_eq!(
        sha256(b"abc").as_slice(),
        hex_decode("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad").as_slice()
    );
    let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    let expected = hex_decode("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    assert_eq!(sha256(msg).as_slice(), expected.as_slice());

    // Streaming Sha256 matches one-shot sha256.
    let mut h = Sha256::new();
    h.update(&msg[..17]);
    h.update(&msg[17..]);
    assert_eq!(h.finalize().as_slice(), expected.as_slice());
}

#[test]
fn rfc_4231_hmac_sha256_vectors() {
    // Test Case 1
    let key1 = [0x0bu8; 20];
    let mac1 = hmac_sha256(&key1, b"Hi There");
    assert_eq!(
        mac1.as_slice(),
        hex_decode("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7").as_slice()
    );

    // Test Case 2
    let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        mac2.as_slice(),
        hex_decode("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843").as_slice()
    );

    // Test Case 6 (key longer than block size: 131 bytes of 0xaa)
    let key6 = [0xaau8; 131];
    let mac6 = hmac_sha256(
        &key6,
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    assert_eq!(
        mac6.as_slice(),
        hex_decode("60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54").as_slice()
    );
}

#[test]
fn rfc_8439_aead_vectors() {
    // RFC 8439 Section 2.8.2 AEAD vector
    let key: [u8; 32] =
        hex_decode("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
    let nonce: [u8; 12] = hex_decode("070000004041424344454647").try_into().unwrap();
    let aad = hex_decode("50515253c0c1c2c3c4c5c6c7");
    let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
    let expected_ct = hex_decode(
        "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6\
         3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36\
         92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc\
         3ff4def08e4b7a9de576d26586cec64b6116",
    );
    let expected_tag = hex_decode("1ae10b594f09e26a7e902ecbd0600691");

    let (ct, tag) = aead_seal(&key, &nonce, &aad, plaintext);
    assert_eq!(ct, expected_ct);
    assert_eq!(tag.as_slice(), expected_tag.as_slice());

    let opened = aead_open(&key, &nonce, &aad, &ct, &tag).unwrap();
    assert_eq!(opened, plaintext);

    // Tamper detection leaves in-place buffer untouched.
    let mut bad_ct = ct.clone();
    bad_ct[0] ^= 0x01;
    let snapshot = bad_ct.clone();
    assert_eq!(
        aead_open_in_place(&key, &nonce, &aad, &mut bad_ct, &tag),
        Err(CryptoError::AuthenticationFailed)
    );
    assert_eq!(bad_ct, snapshot);

    assert_eq!(
        aead_open(&key, &nonce, &aad, &bad_ct, &tag),
        Err(CryptoError::AuthenticationFailed)
    );
}

#[test]
fn ct_eq_checks_length_and_contents() {
    assert!(ct_eq(b"hello", b"hello"));
    assert!(!ct_eq(b"hello", b"hellO"));
    assert!(!ct_eq(b"hello", b"hell"));
    assert!(ct_eq(b"", b""));
}
