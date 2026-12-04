use super::*;

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    let clean: String = hex.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(clean.len().is_multiple_of(2));
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn rfc8448_sha256_key_schedule_vectors() {
    // RFC 8448 §3 Simple 1-RTT Handshake test vectors (TLS_AES_128_GCM_SHA256).
    let suite = Tls13CipherSuite::Aes128GcmSha256;
    let zeros = [0u8; 32];
    let early = hkdf_extract(suite, None, &zeros);
    assert_eq!(
        early.as_slice(),
        hex_to_bytes("33ad0a1c607ec03b09e6cd9893680ce210adf300aa1f2660e1b22e10f170f92a")
    );

    let empty_hash = hash_bytes(suite, &[]);
    let derived = derive_secret(suite, early.as_slice(), b"derived", empty_hash.as_slice());
    assert_eq!(
        derived.as_slice(),
        hex_to_bytes("6f2615a108c702c5678f54fc9dbab69716c076189c48250cebeac3576c3611ba")
    );

    let shared_secret =
        hex_to_bytes("8bd4054fb55b9d63fdfbacf9f04b9f0d35e6d63f537563efd46272900f89492d");
    let hs_secret = hkdf_extract(suite, Some(derived.as_slice()), &shared_secret);
    assert_eq!(
        hs_secret.as_slice(),
        hex_to_bytes("1dc826e93606aa6fdc0aadc12f741b01046aa6b99f691ed221a9f0ca043fbeac")
    );

    // RFC 8448 §3 client_handshake_traffic_secret -> key & iv derivation.
    let ch_sh_hash =
        hex_to_bytes("860c06edc07858ee8e78f0e7428c58edd6b43f2ca3e6e95f02ed063cf0e1cad8");
    let c_hs = derive_secret(suite, hs_secret.as_slice(), b"c hs traffic", &ch_sh_hash);
    assert_eq!(
        c_hs.as_slice(),
        hex_to_bytes("b3eddb126e067f35a780b3abf45e2d8f3b1a950738f52e9600746a0e27a55a21")
    );
    let (key, klen, iv) = derive_traffic_key_and_iv(suite, c_hs.as_slice());
    assert_eq!(klen, 16);
    assert_eq!(&key[..16], hex_to_bytes("dbfaa693d1762c5b666af5d950258d01"));
    assert_eq!(iv.as_slice(), hex_to_bytes("5bd3c71b836e0b76bb73265f"));
}

#[test]
fn aead_round_trip_all_three_suites() {
    for suite in [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ] {
        let key = [0x42u8; 32];
        let nonce = [0x11u8; 12];
        let aad = [23u8, 3, 3, 0, 29];
        let cipher = AeadCipher::new(suite, &key[..suite.key_len()]).unwrap();

        let mut buf = b"hello rvisor".to_vec();
        buf.push(23); // inner content type
        let tag = cipher
            .seal_in_place_detached(&nonce, &aad, &mut buf)
            .unwrap();
        buf.extend_from_slice(&tag);

        let pt_len = cipher
            .open_in_place_combined(&nonce, &aad, &mut buf)
            .unwrap();
        assert_eq!(&buf[..pt_len], b"hello rvisor\x17");

        // Flipping a bit in tag/ciphertext must fail authentication.
        buf[0] ^= 0x01;
        assert_eq!(
            cipher.open_in_place_combined(&nonce, &aad, &mut buf),
            Err(CryptoError::DecryptFailed)
        );
    }
}

#[test]
fn finished_mac_round_trip_and_tamper_detection() {
    for suite in [
        Tls13CipherSuite::Aes128GcmSha256,
        Tls13CipherSuite::Aes256GcmSha384,
        Tls13CipherSuite::ChaCha20Poly1305Sha256,
    ] {
        let base = [0x7au8; 48];
        let hash = [0x33u8; 48];
        let hlen = suite.hash_len();
        let mac = compute_finished_verify_data(suite, &base[..hlen], &hash[..hlen]);
        assert!(verify_finished_verify_data(
            suite,
            &base[..hlen],
            &hash[..hlen],
            mac.as_slice()
        ));
        let mut bad = mac.as_slice().to_vec();
        bad[0] ^= 0xff;
        assert!(!verify_finished_verify_data(
            suite,
            &base[..hlen],
            &hash[..hlen],
            &bad
        ));
    }
}
