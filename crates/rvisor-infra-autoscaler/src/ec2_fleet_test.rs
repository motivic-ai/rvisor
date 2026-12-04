use super::*;

#[test]
fn percent_encode_and_form_params() {
    assert_eq!(
        percent_encode_rfc3986("abc-123_456.789~"),
        "abc-123_456.789~"
    );
    assert_eq!(percent_encode_rfc3986("$Default"), "%24Default");
    assert_eq!(percent_encode_rfc3986("rvisor:cluster"), "rvisor%3Acluster");
    let encoded = encode_form_params(&[
        ("Action".to_owned(), "CreateFleet".to_owned()),
        ("Tag.1.Key".to_owned(), "rvisor:cluster".to_owned()),
    ]);
    assert_eq!(encoded, "Action=CreateFleet&Tag.1.Key=rvisor%3Acluster");
}

#[test]
fn endpoint_parser_handles_http_https_ports_and_ipv6() {
    let p1 = parse_endpoint_url("https://ec2.us-west-2.amazonaws.com/").unwrap();
    assert!(p1.is_https);
    assert_eq!(p1.host, "ec2.us-west-2.amazonaws.com");
    assert_eq!(p1.port, 443);
    assert_eq!(p1.host_header, "ec2.us-west-2.amazonaws.com");
    assert_eq!(p1.connect_addr, "ec2.us-west-2.amazonaws.com:443");
    assert_eq!(p1.path, "/");

    let p2 = parse_endpoint_url("http://127.0.0.1:4566/ec2").unwrap();
    assert!(!p2.is_https);
    assert_eq!(p2.host, "127.0.0.1");
    assert_eq!(p2.port, 4566);
    assert_eq!(p2.host_header, "127.0.0.1:4566");
    assert_eq!(p2.connect_addr, "127.0.0.1:4566");
    assert_eq!(p2.path, "/ec2");

    let p3 = parse_endpoint_url("http://[::1]:8080").unwrap();
    assert_eq!(p3.host, "::1");
    assert_eq!(p3.port, 8080);
    assert_eq!(p3.host_header, "[::1]:8080");
    assert_eq!(p3.connect_addr, "[::1]:8080");
    assert_eq!(p3.path, "/");
}
