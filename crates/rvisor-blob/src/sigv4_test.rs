use super::*;

#[test]
fn rfc4231_hmac_sha256_vectors() {
    // Test Case 1: Key = 20 bytes of 0x0b, Data = "Hi There"
    let key1 = [0x0bu8; 20];
    let mac1 = hmac_sha256(&key1, b"Hi There");
    assert_eq!(
        hex_encode(&mac1),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );

    // Test Case 2: Key = "Jefe", Data = "what do ya want for nothing?"
    let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    assert_eq!(
        hex_encode(&mac2),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );

    // Test Case 6: Key > 64 bytes (131 bytes of 0xaa)
    let key6 = [0xaau8; 131];
    let mac6 = hmac_sha256(
        &key6,
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    assert_eq!(
        hex_encode(&mac6),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

#[test]
fn official_aws_s3_sigv4_vectors() {
    let creds = S3Credentials::new(
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    );

    // Official AWS S3 SigV4 Example 1: GET Object with Range header
    let signed_get = sign_request(&SigV4Request {
        method: "GET",
        canonical_path: "/test.txt",
        query: &[],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[("Range".into(), "bytes=0-9".into())],
        payload: b"",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    });
    assert_eq!(
        signed_get.signature,
        "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
    );
    assert_eq!(
        signed_get.signed_header_names,
        "host;range;x-amz-content-sha256;x-amz-date"
    );

    // Official AWS S3 SigV4 Example 2: PUT Object with special char '$' and payload
    let signed_put = sign_request(&SigV4Request {
        method: "PUT",
        canonical_path: "/test$file.text",
        query: &[],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[
            ("Date".into(), "Fri, 24 May 2013 00:00:00 GMT".into()),
            ("x-amz-storage-class".into(), "REDUCED_REDUNDANCY".into()),
        ],
        payload: b"Welcome to Amazon S3.",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    });
    assert_eq!(
        signed_put.signature,
        "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
    );

    // Official AWS S3 SigV4 Example 3: GET Bucket (List Objects) with query params
    let signed_list = sign_request(&SigV4Request {
        method: "GET",
        canonical_path: "/",
        query: &[
            ("prefix".into(), "J".into()),
            ("max-keys".into(), "2".into()),
        ],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[],
        payload: b"",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    });
    assert_eq!(
        signed_list.signature,
        "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
    );
}

// AWS SigV4 test suite (`aws-sig-v4-test-suite`, as vendored in awslabs/aws-c-auth
// `tests/aws-signing-test-suite/v4/<name>/header-*.txt`): service `service`, unsigned body.
fn aws_suite_vector(
    method: &str,
    token: Option<&str>,
    expected_canonical: &str,
    expected_sig: &str,
) {
    let mut creds = S3Credentials::new("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY");
    if let Some(t) = token {
        creds = creds.with_session_token(t);
    }
    let signed = sign(
        &SigV4Request {
            method,
            canonical_path: "/",
            query: &[],
            host: "example.amazonaws.com",
            extra_headers: &[],
            payload: b"",
            region: "us-east-1",
            service: "service",
            credentials: &creds,
            amz_date: "20150830T123600Z",
        },
        false,
    );
    assert_eq!(signed.canonical_request, expected_canonical);
    assert_eq!(signed.signature, expected_sig);
    assert_eq!(signed.x_amz_security_token.as_deref(), token);
}

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[test]
fn aws_suite_get_vanilla() {
    aws_suite_vector(
        "GET",
        None,
        &format!(
            "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\n{EMPTY_SHA256}"
        ),
        "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31",
    );
}

#[test]
fn aws_suite_get_vanilla_with_session_token() {
    let token = "6e86291e8372ff2a2260956d9b8aae1d763fbf315fa00fa31553b73ebf194267";
    aws_suite_vector(
        "GET",
        Some(token),
        &format!(
            "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\nx-amz-security-token:{token}\n\nhost;x-amz-date;x-amz-security-token\n{EMPTY_SHA256}"
        ),
        "07ec1639c89043aa0e3e2de82b96708f198cceab042d4a97044c66dd9f74e7f8",
    );
}

#[test]
fn aws_suite_post_sts_header_before() {
    let token = "AQoDYXdzEPT//////////wEXAMPLEtc764bNrC9SAPBSM22wDOk4x4HIZ8j4FZTwdQWLWsKWHGBuFqwAeMicRXmxfpSPfIeoIYRqTflfKD8YUuwthAx7mSEI/qkPpKPi/kMcGdQrmGdeehM4IC1NtBmUpp2wUE8phUZampKsburEDy0KPkyQDYwT7WZ0wq5VSXDvp75YU9HFvlRd8Tx6q6fE8YQcHNVXAkiY9q6d+xo0rKwT38xVqr7ZD0u0iPPkUL64lIZbqBAz+scqKmlzm8FDrypNC9Yjc8fPOLn9FX9KSYvKTr4rvx3iSIlTJabIQwj2ICCR/oLxBA==";
    aws_suite_vector(
        "POST",
        Some(token),
        &format!(
            "POST\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\nx-amz-security-token:{token}\n\nhost;x-amz-date;x-amz-security-token\n{EMPTY_SHA256}"
        ),
        "85d96828115b5dc0cfc3bd16ad9e210dd772bbebba041836c64533a82be05ead",
    );
}

#[test]
fn s3_session_token_is_signed_and_returned() {
    let creds = S3Credentials::new(
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
    )
    .with_session_token("tok/en+==");
    let signed = sign_request(&SigV4Request {
        method: "GET",
        canonical_path: "/test.txt",
        query: &[],
        host: "examplebucket.s3.amazonaws.com",
        extra_headers: &[("x-amz-security-token".into(), "spoofed".into())],
        payload: b"",
        region: "us-east-1",
        service: "s3",
        credentials: &creds,
        amz_date: "20130524T000000Z",
    });
    assert_eq!(
        signed.signed_header_names,
        "host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
    );
    assert!(
        signed
            .canonical_request
            .contains("\nx-amz-security-token:tok/en+==\n")
    );
    assert_eq!(signed.x_amz_security_token.as_deref(), Some("tok/en+=="));
}

#[test]
fn http_and_iso8601_date_roundtrips() {
    // RFC 7231 example date: Sun, 06 Nov 1994 08:49:37 GMT == 784111777
    let secs = 784_111_777u64;
    let http = format_http_date(secs);
    assert_eq!(http, "Sun, 06 Nov 1994 08:49:37 GMT");
    assert_eq!(parse_http_date_ms(&http), Some(secs * 1_000));

    // 2013-05-24T00:00:00Z == 1369353600
    let s3_secs = 1_369_353_600u64;
    assert_eq!(format_amz_date(s3_secs), "20130524T000000Z");
    assert_eq!(format_http_date(s3_secs), "Fri, 24 May 2013 00:00:00 GMT");
    let iso = format_iso8601_utc_ms(s3_secs * 1_000 + 456);
    assert_eq!(iso, "2013-05-24T00:00:00.456Z");
    assert_eq!(parse_iso8601_utc_ms(&iso), Some(s3_secs * 1_000 + 456));
    assert_eq!(
        parse_iso8601_utc_ms("2013-05-24T00:00:00Z"),
        Some(s3_secs * 1_000)
    );
    assert_eq!(
        parse_iso8601_utc_ms("2013-05-24T00:00:00+00:00"),
        Some(s3_secs * 1_000)
    );
}

#[test]
fn rfc1321_md5_and_base64_vectors() {
    assert_eq!(hex_encode(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex_encode(&md5(b"a")), "0cc175b9c0f1b6a831c399e269772661");
    assert_eq!(hex_encode(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        hex_encode(&md5(b"message digest")),
        "f96b697d7cb7938d525a2f31aaf161d0"
    );
    assert_eq!(
        hex_encode(&md5(b"abcdefghijklmnopqrstuvwxyz")),
        "c3fcd3d76192e4007dfb496cca67e13b"
    );
    assert_eq!(
        hex_encode(&md5(
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
        )),
        "d174ab98d277d9f5a5611c2c9f419d9f"
    );
    assert_eq!(
        rvisor_common::base64::encode_std(&md5(b"")),
        "1B2M2Y8AsgTpgAmY7PhCfg=="
    );
    assert_eq!(rvisor_common::base64::encode_std(b"foobar"), "Zm9vYmFy");
    assert_eq!(rvisor_common::base64::encode_std(b"f"), "Zg==");
    assert_eq!(rvisor_common::base64::encode_std(b"fo"), "Zm8=");
}
