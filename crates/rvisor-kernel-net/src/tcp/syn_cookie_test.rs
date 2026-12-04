use super::*;

#[test]
fn syn_cookie_roundtrip_and_tamper_rejection() {
    let secret = SynCookieSecret::default();
    let lip = IpAddrBytes::v4(10, 0, 0, 1);
    let rip = IpAddrBytes::v4(10, 0, 0, 2);
    let (cookie, tsval) = secret.generate(
        &lip,
        80,
        &rip,
        40000,
        0x1234_5678,
        1460,
        Some(7),
        true,
        true,
        128_000_000,
    );

    let decoded = secret
        .verify(
            &lip,
            80,
            &rip,
            40000,
            0x1234_5679,
            cookie.wrapping_add(1),
            Some(tsval),
            130_000_000,
        )
        .expect("valid cookie");
    assert_eq!(decoded.mss, 1460);
    assert_eq!(decoded.snd_wscale, Some(7));
    assert!(decoded.sack_permitted);
    assert!(decoded.ts_enabled);

    // Tampered ack_num rejected.
    assert!(
        secret
            .verify(
                &lip,
                80,
                &rip,
                40000,
                0x1234_5679,
                cookie.wrapping_add(2),
                Some(tsval),
                130_000_000,
            )
            .is_none()
    );

    // Expired bucket (> 128s later) rejected.
    assert!(
        secret
            .verify(
                &lip,
                80,
                &rip,
                40000,
                0x1234_5679,
                cookie.wrapping_add(1),
                Some(tsval),
                320_000_000,
            )
            .is_none()
    );
}
