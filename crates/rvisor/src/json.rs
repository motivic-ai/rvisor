#![allow(dead_code)]

//! Thin RFC 8259 JSON adapter over `rvisor_common::json`.
//!
//! Preserves exact `u64` / `i64` integer precision for identifiers and timestamps
//! and distinguishes integers from floating-point numbers.

use std::collections::BTreeMap;

use rvisor_common::json::{Map, Number, Value};
use rvisor_sdk::{Error, Result};

/// An ordered JSON object map.
pub type JsonObject = BTreeMap<String, JsonValue>;

/// Numeric value preserving exact integer range where possible.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonNumber {
    Uint(u64),
    Int(i64),
    Float(f64),
}

impl JsonNumber {
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::Uint(v) => Some(v),
            Self::Int(v) => u64::try_from(v).ok(),
            Self::Float(_) => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int(v) => Some(v),
            Self::Uint(v) => i64::try_from(v).ok(),
            Self::Float(_) => None,
        }
    }

    pub fn as_f64(&self) -> f64 {
        match *self {
            Self::Uint(v) => v as f64,
            Self::Int(v) => v as f64,
            Self::Float(v) => v,
        }
    }
}

/// Dynamic JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(JsonNumber),
    String(String),
    Array(Vec<JsonValue>),
    Object(JsonObject),
}

impl JsonValue {
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(n.as_f64()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(arr) => Some(arr.as_slice()),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&JsonObject> {
        match self {
            Self::Object(obj) => Some(obj),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object()?.get(key)
    }

    /// Serialize this JSON value into a compact UTF-8 JSON string.
    pub fn to_json_string(&self) -> String {
        rvisor_common::json::to_string(&to_serde_value(self))
    }

    /// Serialize this JSON value with 2-space indentation.
    pub fn to_json_pretty(&self) -> String {
        rvisor_common::json::to_string_pretty(&to_serde_value(self))
    }
}

impl From<bool> for JsonValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<u32> for JsonValue {
    fn from(v: u32) -> Self {
        Self::Number(JsonNumber::Uint(u64::from(v)))
    }
}

impl From<u64> for JsonValue {
    fn from(v: u64) -> Self {
        Self::Number(JsonNumber::Uint(v))
    }
}

impl From<i32> for JsonValue {
    fn from(v: i32) -> Self {
        Self::Number(JsonNumber::Int(i64::from(v)))
    }
}

impl From<i64> for JsonValue {
    fn from(v: i64) -> Self {
        Self::Number(JsonNumber::Int(v))
    }
}

impl From<f64> for JsonValue {
    fn from(v: f64) -> Self {
        Self::Number(JsonNumber::Float(v))
    }
}

impl From<String> for JsonValue {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

impl From<&str> for JsonValue {
    fn from(v: &str) -> Self {
        Self::String(v.to_owned())
    }
}

/// Escape and append a JSON string (including surrounding double quotes).
pub fn write_escaped_string(s: &str, out: &mut String) {
    out.push_str(&rvisor_common::json::to_string(&Value::String(
        s.to_owned(),
    )));
}

fn to_serde_value(val: &JsonValue) -> Value {
    match val {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(b) => Value::Bool(*b),
        JsonValue::Number(JsonNumber::Uint(v)) => Value::Number(Number::from(*v)),
        JsonValue::Number(JsonNumber::Int(v)) => Value::Number(Number::from(*v)),
        JsonValue::Number(JsonNumber::Float(v)) => {
            Number::from_f64(*v).map_or(Value::Null, Value::Number)
        }
        JsonValue::String(s) => Value::String(s.clone()),
        JsonValue::Array(items) => Value::Array(items.iter().map(to_serde_value).collect()),
        JsonValue::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), to_serde_value(v));
            }
            Value::Object(out)
        }
    }
}

fn from_serde_value(val: Value) -> Result<JsonValue> {
    match val {
        Value::Null => Ok(JsonValue::Null),
        Value::Bool(b) => Ok(JsonValue::Bool(b)),
        Value::Number(n) => {
            if let Some(v) = n.as_u64() {
                Ok(JsonValue::Number(JsonNumber::Uint(v)))
            } else if let Some(v) = n.as_i64() {
                Ok(JsonValue::Number(JsonNumber::Int(v)))
            } else if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                Ok(JsonValue::Number(JsonNumber::Float(f)))
            } else {
                Err(Error::Protocol(format!("non-finite JSON number `{n}`")))
            }
        }
        Value::String(s) => Ok(JsonValue::String(s)),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(from_serde_value(item)?);
            }
            Ok(JsonValue::Array(out))
        }
        Value::Object(map) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                out.insert(k, from_serde_value(v)?);
            }
            Ok(JsonValue::Object(out))
        }
    }
}

/// Parse an RFC 8259 JSON document.
pub fn parse_json(input: &str) -> Result<JsonValue> {
    let val = rvisor_common::json::parse_str(input, usize::MAX)
        .map_err(|e| Error::Protocol(e.to_string()))?;
    from_serde_value(val)
}
