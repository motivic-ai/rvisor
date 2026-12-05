use super::*;

fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parse_secret_set_supports_value_sources_and_rejects_conflicts() {
    let mut g = GlobalOpts::default();
    let parsed = parse_secret_set_args(
        &mut g,
        &strs(&[
            "OPENAI_API_KEY",
            "--value",
            "sk-123",
            "--description",
            "prod",
            "--allowed-host",
            "api.openai.com",
            "--json",
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(parsed.name, "OPENAI_API_KEY");
    assert_eq!(
        parsed.value_source,
        SecretValueSource::Inline("sk-123".into())
    );
    assert_eq!(parsed.description.as_deref(), Some("prod"));
    assert_eq!(parsed.allowed_hosts, vec!["api.openai.com"]);
    assert!(g.json);

    let mut g2 = GlobalOpts::default();
    assert!(
        parse_secret_set_args(
            &mut g2,
            &strs(&["OPENAI_API_KEY", "--value", "a", "--value-stdin"])
        )
        .is_err()
    );

    let mut g3 = GlobalOpts::default();
    assert!(parse_secret_set_args(&mut g3, &strs(&["OPENAI_API_KEY"])).is_err());

    let mut g4 = GlobalOpts::default();
    assert!(parse_secret_set_args(&mut g4, &strs(&["../evil", "--value", "a"])).is_err());
}
