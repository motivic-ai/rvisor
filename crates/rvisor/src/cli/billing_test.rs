use super::*;

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parse_billing_usage_and_ledger_validate_ranges() {
    let mut g = GlobalOpts::default();
    let usage = parse_usage_args(
        &mut g,
        &strs(&["--start-unix-ms", "100", "--end-unix-ms", "200", "--json"]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(usage.start_unix_ms, Some(100));
    assert_eq!(usage.end_unix_ms, Some(200));
    assert!(g.json);

    let mut g_bad = GlobalOpts::default();
    assert!(
        parse_usage_args(
            &mut g_bad,
            &strs(&["--start-unix-ms", "300", "--end-unix-ms", "200"])
        )
        .is_err()
    );

    let mut g2 = GlobalOpts::default();
    let ledger = parse_ledger_args(
        &mut g2,
        &strs(&[
            "--cursor",
            "c1",
            "--limit",
            "20",
            "--start-unix-ms",
            "10",
            "--end-unix-ms",
            "20",
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(ledger.cursor.as_deref(), Some("c1"));
    assert_eq!(ledger.limit, Some(20));
    assert_eq!(ledger.start_unix_ms, Some(10));
    assert_eq!(ledger.end_unix_ms, Some(20));
}
