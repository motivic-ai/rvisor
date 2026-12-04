#![forbid(unsafe_code)]

//! RFC 8259 JSON value model, parser, and serializer backed by `rvisor_common::json`.

use std::collections::BTreeMap;
use std::fmt;

use rvisor_common::json::{Map, Number, Value};

/// A JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            Self::Float(f) if f.fract() == 0.0 => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.as_i64().and_then(|v| u64::try_from(v).ok())
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(f) => Some(*f),
            Self::Int(n) => Some(*n as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object()?.get(key)
    }

    /// Serialize to compact JSON.
    pub fn to_json_compact(&self) -> String {
        rvisor_common::json::to_string(&self.to_common_value())
    }

    /// Serialize to pretty-printed JSON with 2-space indentation.
    pub fn to_json_pretty(&self) -> String {
        let mut out = rvisor_common::json::to_string_pretty(&self.to_common_value());
        out.push('\n');
        out
    }

    fn to_common_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Int(n) => Value::Number(Number::from(*n)),
            Self::Float(f) => Number::from_f64(*f).map_or(Value::Null, Value::Number),
            Self::Str(s) => Value::String(s.clone()),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_common_value).collect()),
            Self::Object(map) => {
                let mut out = Map::new();
                for (k, v) in map {
                    out.insert(k.clone(), v.to_common_value());
                }
                Value::Object(out)
            }
        }
    }

    fn from_common_value(value: Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else {
                    Self::Float(n.as_f64().unwrap_or(0.0))
                }
            }
            Value::String(s) => Self::Str(s),
            Value::Array(items) => {
                Self::Array(items.into_iter().map(Self::from_common_value).collect())
            }
            Value::Object(map) => Self::Object(
                map.into_iter()
                    .map(|(k, v)| (k, Self::from_common_value(v)))
                    .collect(),
            ),
        }
    }
}

pub fn write_escaped_str(out: &mut String, s: &str) {
    out.push_str(&rvisor_common::json::to_string(&Value::String(
        s.to_owned(),
    )));
}

/// Error returned when parsing invalid JSON.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JsonError {
    pub offset: usize,
    pub message: String,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON error at byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for JsonError {}

/// Parse a JSON document into a [`JsonValue`].
pub fn parse(input: &str) -> Result<JsonValue, JsonError> {
    rvisor_common::json::parse_str(input, usize::MAX)
        .map(JsonValue::from_common_value)
        .map_err(|e| JsonError {
            offset: 0,
            message: e.to_string(),
        })
}
