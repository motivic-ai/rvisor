use super::*;

#[test]
fn proxy_v2_ipv4_ipv6_tlvs_and_partial_reads() {
    let client_v4: SocketAddr = "203.0.113.42:54321".parse().unwrap();
    let dest_v4: SocketAddr = "198.51.100.1:443".parse().unwrap();
    let tlvs = vec![
        ProxyV2Tlv {
            kind: 0x01,
            value: b"h2".to_vec(),
        },
        ProxyV2Tlv {
            kind: 0x02,
            value: b"app.example.test".to_vec(),
        },
    ];
    let raw_tlvs = encode_proxy_v2_tlvs(&tlvs);
    let mut wire = encode_proxy_v2(client_v4, dest_v4, &raw_tlvs);
    let header_len = wire.len();
    wire.extend_from_slice(b"TLS_CLIENT_HELLO_BYTES");

    for i in 0..header_len {
        assert_eq!(parse_proxy_v2(&wire[..i]), Ok(None));
    }

    let (hdr, consumed) = parse_proxy_v2(&wire).unwrap().unwrap();
    assert_eq!(consumed, header_len);
    assert_eq!(
        hdr,
        ProxyV2Header::Proxy {
            client_addr: client_v4,
            dest_addr: dest_v4,
            tlvs,
        }
    );
    assert_eq!(&wire[consumed..], b"TLS_CLIENT_HELLO_BYTES");

    let client_v6: SocketAddr = "[2001:db8::99]:40000".parse().unwrap();
    let dest_v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
    let wire6 = encode_proxy_v2(client_v6, dest_v6, &[]);
    let (hdr6, consumed6) = parse_proxy_v2(&wire6).unwrap().unwrap();
    assert_eq!(consumed6, 16 + 36);
    assert_eq!(
        hdr6,
        ProxyV2Header::Proxy {
            client_addr: client_v6,
            dest_addr: dest_v6,
            tlvs: Vec::new(),
        }
    );

    let local = encode_proxy_v2_local();
    assert_eq!(
        parse_proxy_v2(&local).unwrap(),
        Some((ProxyV2Header::Local { tlvs: Vec::new() }, 16))
    );
}

#[test]
fn proxy_v2_rejects_bad_signature_and_truncated_tlv() {
    assert_eq!(
        parse_proxy_v2(b"GET / HTTP/1.1\r\n"),
        Err(ProxyV2Error::InvalidSignature)
    );
    let client_v4: SocketAddr = "203.0.113.1:1000".parse().unwrap();
    let dest_v4: SocketAddr = "198.51.100.1:443".parse().unwrap();
    // Truncated TLV declaring length 5 with only 2 value bytes.
    let bad = encode_proxy_v2(client_v4, dest_v4, &[0x01, 0x00, 0x05, b'h', b'2']);
    assert_eq!(parse_proxy_v2(&bad), Err(ProxyV2Error::MalformedTlv));
}
