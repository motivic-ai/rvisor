use super::*;

#[test]
fn json_roundtrip_escapes_and_integers() {
    let mut obj = JsonObject::new();
    obj.insert("msg".into(), JsonValue::from("hi \"there\"\n\\\t\u{0007}"));
    obj.insert("big_u64".into(), JsonValue::from(u64::MAX));
    obj.insert("neg_i32".into(), JsonValue::from(-15i32));
    obj.insert("flag".into(), JsonValue::from(true));
    obj.insert("empty".into(), JsonValue::Null);
    let serialized = JsonValue::Object(obj).to_json_string();
    let parsed = parse_json(&serialized).expect("re-parse");
    let map = parsed.as_object().expect("object");
    assert_eq!(
        map.get("msg").and_then(JsonValue::as_str),
        Some("hi \"there\"\n\\\t\u{0007}")
    );
    assert_eq!(
        map.get("big_u64").and_then(JsonValue::as_u64),
        Some(u64::MAX)
    );
    assert_eq!(map.get("neg_i32").and_then(JsonValue::as_i64), Some(-15));
    assert_eq!(map.get("flag").and_then(JsonValue::as_bool), Some(true));
    assert!(map.get("empty").is_some_and(JsonValue::is_null));
}

#[test]
fn json_surrogate_pair_and_depth_limit() {
    let parsed = parse_json(r#"{"emoji":"\uD83D\uDE80"}"#).expect("surrogate pair");
    assert_eq!(
        parsed
            .as_object()
            .and_then(|o| o.get("emoji"))
            .and_then(JsonValue::as_str),
        Some("🚀")
    );

    let deep = format!("{}{}", "[".repeat(100), "]".repeat(100));
    assert!(parse_json(&deep).is_err());
}
