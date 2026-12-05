// @generated placeholder — regenerate via `rvrpc-codegen` on Linux x86-64.
#![forbid(unsafe_code)]
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fmt;

use rvisor_common::http1::percent_encode;
use rvisor_common::json::{self, JsonError, Map, Number, Value};

pub const API_NAME: &str = "rvisor";
pub const API_VERSION: &str = "1.0.0";
pub const API_BASE_PATH: &str = "/v1";
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";
pub const MAX_WIRE_JSON_BYTES: usize = 16 * 1024 * 1024;

pub type JsonValue = Value;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BodyFormat {
    Json,
    Bytes,
    Ndjson,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WireDecodeError {
    Json(JsonError),
    InvalidValue { field: String, detail: String },
}

impl fmt::Display for WireDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(err) => err.fmt(f),
            Self::InvalidValue { field, detail } => {
                write!(f, "invalid value for field {field:?}: {detail}")
            }
        }
    }
}

impl std::error::Error for WireDecodeError {}

impl From<JsonError> for WireDecodeError {
    fn from(err: JsonError) -> Self {
        Self::Json(err)
    }
}

pub fn percent_encode_segment(s: &str) -> String {
    percent_encode(s)
}

pub trait WireEncode {
    fn to_json_value(&self) -> Value;
}

pub trait WireDecode: Sized {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError>;
}

fn insert_field<T: WireEncode>(map: &mut Map<String, Value>, key: &str, val: &T) {
    map.insert(key.to_owned(), val.to_json_value());
}

fn decode_req<T: WireDecode>(obj: &Map<String, Value>, field: &str) -> Result<T, WireDecodeError> {
    match obj.get(field) {
        Some(Value::Null) | None => Err(WireDecodeError::Json(JsonError::MissingField(
            field.to_owned(),
        ))),
        Some(val) => T::from_json_value_at(val, field),
    }
}

fn decode_opt<T: WireDecode>(
    obj: &Map<String, Value>,
    field: &str,
) -> Result<Option<T>, WireDecodeError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(val) => T::from_json_value_at(val, field).map(Some),
    }
}

impl WireEncode for String {
    fn to_json_value(&self) -> Value {
        Value::String(self.clone())
    }
}

impl WireDecode for String {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        val.as_str().map(str::to_owned).ok_or_else(|| {
            WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "a string",
            })
        })
    }
}

impl WireEncode for bool {
    fn to_json_value(&self) -> Value {
        Value::Bool(*self)
    }
}

impl WireDecode for bool {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        val.as_bool().ok_or_else(|| {
            WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "a boolean",
            })
        })
    }
}

impl WireEncode for u16 {
    fn to_json_value(&self) -> Value {
        Value::Number(Number::from(*self))
    }
}

impl WireEncode for u32 {
    fn to_json_value(&self) -> Value {
        Value::Number(Number::from(*self))
    }
}

impl WireEncode for u64 {
    fn to_json_value(&self) -> Value {
        Value::Number(Number::from(*self))
    }
}

impl WireEncode for i32 {
    fn to_json_value(&self) -> Value {
        Value::Number(Number::from(*self))
    }
}

impl WireEncode for i64 {
    fn to_json_value(&self) -> Value {
        Value::Number(Number::from(*self))
    }
}

impl WireDecode for u64 {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        val.as_u64().ok_or_else(|| {
            WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "an unsigned 64-bit integer",
            })
        })
    }
}

impl WireDecode for u32 {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        let raw = u64::from_json_value_at(val, field)?;
        u32::try_from(raw).map_err(|_| WireDecodeError::InvalidValue {
            field: field.to_owned(),
            detail: format!("integer {raw} out of u32 range"),
        })
    }
}

impl WireDecode for u16 {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        let raw = u64::from_json_value_at(val, field)?;
        u16::try_from(raw).map_err(|_| WireDecodeError::InvalidValue {
            field: field.to_owned(),
            detail: format!("integer {raw} out of u16 range"),
        })
    }
}

impl WireDecode for i64 {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        val.as_i64().ok_or_else(|| {
            WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "a signed 64-bit integer",
            })
        })
    }
}

impl WireDecode for i32 {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        let raw = i64::from_json_value_at(val, field)?;
        i32::try_from(raw).map_err(|_| WireDecodeError::InvalidValue {
            field: field.to_owned(),
            detail: format!("integer {raw} out of i32 range"),
        })
    }
}

impl WireEncode for f64 {
    fn to_json_value(&self) -> Value {
        Number::from_f64(*self).map_or(Value::Null, Value::Number)
    }
}

impl WireDecode for f64 {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        let Some(n) = val.as_f64() else {
            return Err(WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "a finite number",
            }));
        };
        if !n.is_finite() {
            return Err(WireDecodeError::InvalidValue {
                field: field.to_owned(),
                detail: String::from("number must be finite"),
            });
        }
        Ok(n)
    }
}

impl WireEncode for Value {
    fn to_json_value(&self) -> Value {
        self.clone()
    }
}

impl WireDecode for Value {
    fn from_json_value_at(val: &Value, _field: &str) -> Result<Self, WireDecodeError> {
        Ok(val.clone())
    }
}

impl<T: WireEncode> WireEncode for Vec<T> {
    fn to_json_value(&self) -> Value {
        Value::Array(self.iter().map(WireEncode::to_json_value).collect())
    }
}

impl<T: WireDecode> WireDecode for Vec<T> {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        let arr = val.as_array().ok_or_else(|| {
            WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "an array",
            })
        })?;
        let mut out = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let item_field = format!("{field}[{idx}]");
            out.push(T::from_json_value_at(item, &item_field)?);
        }
        Ok(out)
    }
}

impl<T: WireEncode> WireEncode for BTreeMap<String, T> {
    fn to_json_value(&self) -> Value {
        let mut map = Map::new();
        for (k, v) in self {
            map.insert(k.clone(), v.to_json_value());
        }
        Value::Object(map)
    }
}

impl<T: WireDecode> WireDecode for BTreeMap<String, T> {
    fn from_json_value_at(val: &Value, field: &str) -> Result<Self, WireDecodeError> {
        let obj = val.as_object().ok_or_else(|| {
            WireDecodeError::Json(JsonError::WrongType {
                field: field.to_owned(),
                expected: "an object",
            })
        })?;
        let mut out = BTreeMap::new();
        for (k, v) in obj {
            let item_field = format!("{field}.{k}");
            out.insert(k.clone(), T::from_json_value_at(v, &item_field)?);
        }
        Ok(out)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EndpointSpec {
    pub name: &'static str,
    pub method: &'static str,
    pub path_template: &'static str,
    pub tag: &'static str,
    pub idempotent: bool,
    pub request_format: BodyFormat,
    pub response_format: BodyFormat,
}

pub const ENDPOINTS: &[EndpointSpec] = &[];
