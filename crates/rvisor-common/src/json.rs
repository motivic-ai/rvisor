//! Bounded RFC 8259 JSON parsing, serialization, and ergonomic object accessors.

use std::fmt;

pub use serde::{Deserialize, Serialize};
pub use serde_json::{Map, Number, Value};

/// Error returned by bounded JSON parsing and typed object accessors.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JsonError {
    /// Input exceeded the configured maximum byte size.
    TooLarge { len: usize, max: usize },
    /// Input was not valid UTF-8 or not valid RFC 8259 JSON.
    Parse(String),
    /// Expected a JSON value of a different type.
    WrongType {
        field: String,
        expected: &'static str,
    },
    /// Required object field was missing or `null`.
    MissingField(String),
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len, max } => {
                write!(f, "JSON payload length {len} exceeds maximum {max} bytes")
            }
            Self::Parse(msg) => write!(f, "JSON parse error: {msg}"),
            Self::WrongType { field, expected } => {
                write!(f, "JSON field {field:?} must be {expected}")
            }
            Self::MissingField(field) => write!(f, "missing required JSON field {field:?}"),
        }
    }
}

impl std::error::Error for JsonError {}

/// Parse a JSON string whose length must not exceed `max_bytes`.
pub fn parse_str(input: &str, max_bytes: usize) -> Result<Value, JsonError> {
    if input.len() > max_bytes {
        return Err(JsonError::TooLarge {
            len: input.len(),
            max: max_bytes,
        });
    }
    serde_json::from_str(input).map_err(|e| JsonError::Parse(e.to_string()))
}

/// Parse a JSON byte slice whose length must not exceed `max_bytes`.
pub fn parse_slice(input: &[u8], max_bytes: usize) -> Result<Value, JsonError> {
    if input.len() > max_bytes {
        return Err(JsonError::TooLarge {
            len: input.len(),
            max: max_bytes,
        });
    }
    serde_json::from_slice(input).map_err(|e| JsonError::Parse(e.to_string()))
}

/// Serialize a [`Value`] into compact JSON.
pub fn to_string(value: &Value) -> String {
    serde_json::to_string(value).expect("serde_json::Value serialization cannot fail")
}

/// Serialize a [`Value`] into pretty-printed JSON.
pub fn to_string_pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("serde_json::Value serialization cannot fail")
}

/// Borrow `value` as a JSON object map.
pub fn as_object(value: &Value) -> Result<&Map<String, Value>, JsonError> {
    value.as_object().ok_or_else(|| JsonError::WrongType {
        field: "<root>".to_owned(),
        expected: "an object",
    })
}

/// Extract a required string field from `obj`.
pub fn req_str<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<&'a str, JsonError> {
    match obj.get(field) {
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(Value::Null) | None => Err(JsonError::MissingField(field.to_owned())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "a string",
        }),
    }
}

/// Extract an optional string field from `obj` (treating missing or `null` as `None`).
pub fn opt_str<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>, JsonError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "a string",
        }),
    }
}

/// Extract a required `u64` field from `obj`.
pub fn req_u64(obj: &Map<String, Value>, field: &str) -> Result<u64, JsonError> {
    match obj.get(field) {
        Some(Value::Number(n)) => n.as_u64().ok_or_else(|| JsonError::WrongType {
            field: field.to_owned(),
            expected: "an unsigned 64-bit integer",
        }),
        Some(Value::Null) | None => Err(JsonError::MissingField(field.to_owned())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "an unsigned 64-bit integer",
        }),
    }
}

/// Extract an optional `u64` field from `obj` (treating missing or `null` as `None`).
pub fn opt_u64(obj: &Map<String, Value>, field: &str) -> Result<Option<u64>, JsonError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(Some).ok_or_else(|| JsonError::WrongType {
            field: field.to_owned(),
            expected: "an unsigned 64-bit integer",
        }),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "an unsigned 64-bit integer",
        }),
    }
}

/// Extract a required `i64` field from `obj`.
pub fn req_i64(obj: &Map<String, Value>, field: &str) -> Result<i64, JsonError> {
    match obj.get(field) {
        Some(Value::Number(n)) => n.as_i64().ok_or_else(|| JsonError::WrongType {
            field: field.to_owned(),
            expected: "a signed 64-bit integer",
        }),
        Some(Value::Null) | None => Err(JsonError::MissingField(field.to_owned())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "a signed 64-bit integer",
        }),
    }
}

/// Extract an optional `i64` field from `obj` (treating missing or `null` as `None`).
pub fn opt_i64(obj: &Map<String, Value>, field: &str) -> Result<Option<i64>, JsonError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_i64().map(Some).ok_or_else(|| JsonError::WrongType {
            field: field.to_owned(),
            expected: "a signed 64-bit integer",
        }),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "a signed 64-bit integer",
        }),
    }
}

/// Extract a required boolean field from `obj`.
pub fn req_bool(obj: &Map<String, Value>, field: &str) -> Result<bool, JsonError> {
    match obj.get(field) {
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Null) | None => Err(JsonError::MissingField(field.to_owned())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "a boolean",
        }),
    }
}

/// Extract an optional boolean field from `obj` (treating missing or `null` as `None`).
pub fn opt_bool(obj: &Map<String, Value>, field: &str) -> Result<Option<bool>, JsonError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "a boolean",
        }),
    }
}

/// Extract a required array field from `obj`.
pub fn req_array<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a Vec<Value>, JsonError> {
    match obj.get(field) {
        Some(Value::Array(arr)) => Ok(arr),
        Some(Value::Null) | None => Err(JsonError::MissingField(field.to_owned())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "an array",
        }),
    }
}

/// Extract a required nested object field from `obj`.
pub fn req_object<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
) -> Result<&'a Map<String, Value>, JsonError> {
    match obj.get(field) {
        Some(Value::Object(map)) => Ok(map),
        Some(Value::Null) | None => Err(JsonError::MissingField(field.to_owned())),
        Some(_) => Err(JsonError::WrongType {
            field: field.to_owned(),
            expected: "an object",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_accessors_roundtrip() {
        let raw = r#"{"name":"rvisor","count":42,"delta":-7,"ok":true,"items":[1,2],"nested":{"k":"v"},"empty":null}"#;
        let val = parse_str(raw, 1024).unwrap();
        let obj = as_object(&val).unwrap();
        assert_eq!(req_str(obj, "name").unwrap(), "rvisor");
        assert_eq!(opt_str(obj, "empty").unwrap(), None);
        assert_eq!(opt_str(obj, "missing").unwrap(), None);
        assert_eq!(req_u64(obj, "count").unwrap(), 42);
        assert_eq!(opt_u64(obj, "count").unwrap(), Some(42));
        assert_eq!(req_i64(obj, "delta").unwrap(), -7);
        assert_eq!(opt_i64(obj, "delta").unwrap(), Some(-7));
        assert!(req_bool(obj, "ok").unwrap());
        assert_eq!(opt_bool(obj, "missing").unwrap(), None);
        assert_eq!(req_array(obj, "items").unwrap().len(), 2);
        assert_eq!(
            req_str(req_object(obj, "nested").unwrap(), "k").unwrap(),
            "v"
        );

        let serialized = to_string(&val);
        assert_eq!(parse_slice(serialized.as_bytes(), 1024).unwrap(), val);
        assert!(to_string_pretty(&val).contains('\n'));
    }

    #[test]
    fn enforces_limits_and_types() {
        assert_eq!(
            parse_str("{}", 1),
            Err(JsonError::TooLarge { len: 2, max: 1 })
        );
        assert_eq!(
            parse_slice(b"{}", 1),
            Err(JsonError::TooLarge { len: 2, max: 1 })
        );
        let val = parse_str(r#"{"n":-5}"#, 64).unwrap();
        let obj = as_object(&val).unwrap();
        assert!(matches!(
            req_u64(obj, "n"),
            Err(JsonError::WrongType { .. })
        ));
        assert_eq!(
            req_str(obj, "missing"),
            Err(JsonError::MissingField("missing".to_owned()))
        );
    }
}
