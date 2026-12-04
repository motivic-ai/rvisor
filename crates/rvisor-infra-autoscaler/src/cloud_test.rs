use super::*;

#[test]
fn parses_real_aws_imds_and_eventbridge_payloads() {
    let imds_action = r#"{"action": "terminate", "time": "2026-11-29T03:05:00Z"}"#;
    let notice = parse_imds_spot_action(
        CloudInstanceId::new("i-0123456789abcdef0"),
        imds_action,
        1_795_921_380_000,
    )
    .unwrap();
    assert_eq!(notice.action, SpotAction::Terminate);
    assert_eq!(notice.source, NoticeSource::ImdsV2);
    assert_eq!(
        notice.deadline_unix_ms,
        parse_rfc3339_unix_ms("2026-11-29T03:05:00Z").unwrap()
    );

    let imds_rebalance = r#"{"noticeTime": "2026-11-29T03:00:00Z"}"#;
    let rec =
        parse_imds_rebalance(CloudInstanceId::new("i-0123456789abcdef0"), imds_rebalance).unwrap();
    assert_eq!(rec.source, NoticeSource::ImdsV2);

    let eb_interrupt = r#"{
        "version": "0",
        "id": "1e5527d7-bb36-4607-3370-4164db56a40e",
        "detail-type": "EC2 Spot Instance Interruption Warning",
        "source": "aws.ec2",
        "account": "123456789012",
        "time": "2026-11-29T03:03:00Z",
        "region": "us-east-1",
        "resources": ["arn:aws:ec2:us-east-1:123456789012:instance/i-0abc123"],
        "detail": {
            "instance-id": "i-0abc123",
            "instance-action": "terminate"
        }
    }"#;
    let ev = parse_eventbridge_event(eb_interrupt, 1_795_921_380_000).unwrap();
    match ev {
        CloudEvent::ReclaimNotice(n) => {
            assert_eq!(n.instance_id.as_str(), "i-0abc123");
            assert_eq!(n.action, SpotAction::Terminate);
            assert_eq!(n.source, NoticeSource::EventBridge);
            assert_eq!(
                n.deadline_unix_ms,
                parse_rfc3339_unix_ms("2026-11-29T03:03:00Z").unwrap() + AWS_SPOT_DEFAULT_NOTICE_MS
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn parse_http_url_supports_query_without_slash_and_rejects_crlf() {
    let parsed = parse_http_url("http://127.0.0.1:8080?a=1&b=2").unwrap();
    assert_eq!(parsed.host, "127.0.0.1");
    assert_eq!(parsed.port, 8080);
    assert_eq!(parsed.path_and_query, "/?a=1&b=2");

    assert!(parse_http_url("http://127.0.0.1:8080/foo HTTP/1.1\r\nX-Injected: 1").is_err());
    assert!(validate_http_header_name("").is_err());
    assert!(validate_http_header_name("Bad:Name").is_err());
    assert!(validate_http_header_name("Bad Name").is_err());
    assert!(validate_http_header_value("ok\r\nInjected: 1").is_err());
}

#[test]
fn static_driver_is_strictly_noop() {
    let driver = StaticDriver::new();
    let spec = ShapeClassSpec {
        id: 1,
        name: "static-arm64".to_owned(),
        arch: rvisor_protocol::HostArch::Arm64,
        requires_kvm: true,
        gpu: None,
        pool: CapacityPool::OnDemand,
        worker_cpu_millis: 4000,
        worker_memory_mib: 8192,
        default_notice_ms: 0,
        instance_type: "bare-metal".to_owned(),
        min_workers: 1,
        max_workers: 1,
    };
    assert!(driver.launch_instances(&spec, 3, None).unwrap().is_empty());
    assert!(
        driver
            .terminate_instances(&[CloudInstanceId::new("static-1")])
            .unwrap()
            .is_empty()
    );
    assert!(driver.poll_events().unwrap().is_empty());
    assert!(
        !driver
            .confirm_terminated(&CloudInstanceId::new("static-1"))
            .unwrap()
            .confirmed_terminated
    );
}
