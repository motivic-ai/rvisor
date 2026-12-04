use rvisor_guest::{BINARY_VERSION, BINARY_VERSION_TAG};

use super::args::parse_global_args;
use super::{CliError, cmd_version, format_version_text, version_json};

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn parse_version_flags_and_subcommand() {
    let (opts, sub, args) = parse_global_args(&s(&["-V"])).unwrap();
    assert!(opts.version);
    assert!(sub.is_none());
    assert!(args.is_empty());

    let (opts, sub, args) = parse_global_args(&s(&["--version"])).unwrap();
    assert!(opts.version);
    assert!(sub.is_none());
    assert!(args.is_empty());

    let (opts, sub, args) = parse_global_args(&s(&["version", "--json"])).unwrap();
    assert!(!opts.version);
    assert!(opts.json);
    assert_eq!(sub.as_deref(), Some("version"));
    assert!(args.is_empty());
}

#[test]
fn version_text_and_json_match_protocol_constants() {
    assert_eq!(
        format_version_text(),
        format!("rvisor-guest {BINARY_VERSION_TAG}")
    );
    assert_eq!(
        version_json().to_compact_string(),
        format!(
            r#"{{"binary":"rvisor-guest","binary_version":{BINARY_VERSION},"binary_version_tag":"{BINARY_VERSION_TAG}"}}"#
        )
    );
}

#[test]
fn cmd_version_rejects_extra_args() {
    let err = cmd_version(&s(&["extra"]), false).unwrap_err();
    assert!(matches!(err, CliError::Usage(_)));
}
