//! Minimal zero-dependency RFC 8259 JSON parser and serializer.
//!
//! Preserves exact `u64` / `i64` integer precision for identifiers and timestamps,
//! enforces a nesting depth limit, and properly escapes/unescapes strings including
//! UTF-16 surrogate pairs.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

const MAX_NESTING_DEPTH: usize = 64;

/// Ordered JSON object map.
pub(crate) type JsonObject = BTreeMap<String, JsonValue>;

/// Error returned while parsing a JSON payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct JsonError(pub(crate) String);

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JsonError {}

/// Numeric JSON value preserving exact integer precision.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JsonNumber {
    Uint(u64),
    Int(i64),
    Float(f64),
}

impl JsonNumber {
    pub(crate) fn as_u64(&self) -> Option<u64> {
        match *self {
            Self::Uint(v) => Some(v),
            Self::Int(v) => u64::try_from(v).ok(),
            Self::Float(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int(v) => Some(v),
            Self::Uint(v) => i64::try_from(v).ok(),
            Self::Float(_) => None,
        }
    }
}

/// Dynamic JSON value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Number(JsonNumber),
    String(String),
    Array(Vec<JsonValue>),
    Object(JsonObject),
}

impl JsonValue {
    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match *self {
            Self::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.as_u64(),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn as_object(&self) -> Option<&JsonObject> {
        match self {
            Self::Object(obj) => Some(obj),
            _ => None,
        }
    }

    pub(crate) fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// Serialize this value into a compact UTF-8 JSON string.
    pub(crate) fn to_json_string(&self) -> String {
        let mut out = String::new();
        write_json_value(self, &mut out);
        out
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

/// Escape and append a JSON string (including surrounding quotes).
pub(crate) fn write_escaped_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_number(n: &JsonNumber, out: &mut String) {
    match *n {
        JsonNumber::Uint(v) => {
            let _ = write!(out, "{v}");
        }
        JsonNumber::Int(v) => {
            let _ = write!(out, "{v}");
        }
        JsonNumber::Float(v) => {
            if v.is_finite() {
                let _ = write!(out, "{v}");
            } else {
                out.push_str("null");
            }
        }
    }
}

fn write_json_value(val: &JsonValue, out: &mut String) {
    match val {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(n) => write_json_number(n, out),
        JsonValue::String(s) => write_escaped_string(s, out),
        JsonValue::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_json_value(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            out.push('{');
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_escaped_string(k, out);
                out.push(':');
                write_json_value(v, out);
            }
            out.push('}');
        }
    }
}

/// Parse an RFC 8259 JSON document.
pub(crate) fn parse_json(input: &str) -> Result<JsonValue, JsonError> {
    let mut parser = Parser::new(input);
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(JsonError(format!(
            "unexpected trailing characters in JSON at byte {}",
            parser.pos
        )));
    }
    Ok(value)
}

struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, JsonError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(JsonError(format!(
                "JSON nesting depth exceeded maximum of {MAX_NESTING_DEPTH}"
            )));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(JsonError("unexpected end of JSON input".into()));
        };
        match b {
            b'n' => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            b't' => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            b'f' => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            b'"' => self.parse_string().map(JsonValue::String),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            other => Err(JsonError(format!(
                "unexpected byte 0x{other:02x} in JSON at byte {}",
                self.pos
            ))),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), JsonError> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(JsonError(format!(
                "invalid JSON literal at byte {}",
                self.pos
            )))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, JsonError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(JsonError(format!(
                        "expected ',' or ']' in JSON array at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, JsonError> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(JsonError(format!(
                    "expected string key in JSON object at byte {}",
                    self.pos
                )));
            }
            let key_pos = self.pos;
            let key = self.parse_string()?;
            if map.contains_key(&key) {
                return Err(JsonError(format!(
                    "duplicate key `{key}` in JSON object at byte {key_pos}"
                )));
            }
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(JsonError(format!(
                    "expected ':' after JSON object key at byte {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => {
                    return Err(JsonError(format!(
                        "expected ',' or '}}' in JSON object at byte {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        let mut chunk_start = self.pos;

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    out.push_str(&self.input[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.input[chunk_start..self.pos]);
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| {
                        JsonError("unterminated escape sequence in JSON string".into())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if !self.bytes[self.pos..].starts_with(b"\\u") {
                                    return Err(JsonError(format!(
                                        "unpaired UTF-16 high surrogate \\u{code:04x}"
                                    )));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(JsonError(format!(
                                        "invalid UTF-16 low surrogate \\u{low:04x}"
                                    )));
                                }
                                let combined = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                let ch = char::from_u32(combined).ok_or_else(|| {
                                    JsonError(format!("invalid Unicode scalar U+{combined:X}"))
                                })?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(JsonError(format!(
                                    "unexpected UTF-16 low surrogate \\u{code:04x}"
                                )));
                            } else {
                                let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                    JsonError(format!("invalid Unicode escape \\u{code:04x}"))
                                })?;
                                out.push(ch);
                            }
                        }
                        other => {
                            return Err(JsonError(format!(
                                "invalid escape character 0x{other:02x} in JSON string"
                            )));
                        }
                    }
                    chunk_start = self.pos;
                }
                0x00..=0x1F => {
                    return Err(JsonError(format!(
                        "unescaped control character 0x{b:02x} in JSON string at byte {}",
                        self.pos
                    )));
                }
                _ => self.pos += 1,
            }
        }
        Err(JsonError("unterminated JSON string".into()))
    }

    fn parse_hex4(&mut self) -> Result<u16, JsonError> {
        let Some(hex_bytes) = self.bytes.get(self.pos..self.pos + 4) else {
            return Err(JsonError("truncated \\uXXXX escape in JSON".into()));
        };
        let mut val: u16 = 0;
        for &b in hex_bytes {
            let digit = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => {
                    return Err(JsonError(format!(
                        "invalid hex in \\u escape at byte {}",
                        self.pos
                    )));
                }
            };
            val = (val << 4) | digit;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonNumber, JsonError> {
        let start = self.pos;
        let negative = if self.peek() == Some(b'-') {
            self.pos += 1;
            true
        } else {
            false
        };

        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(JsonError(format!(
                        "leading zero in JSON number at byte {start}"
                    )));
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(JsonError(format!("invalid JSON number at byte {start}")));
            }
        }

        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError(format!(
                    "expected digit after '.' in JSON number at byte {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(JsonError(format!(
                    "expected digit in JSON number exponent at byte {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        let raw = &self.input[start..self.pos];
        if !is_float {
            if negative {
                if let Ok(v) = raw.parse::<i64>() {
                    return Ok(JsonNumber::Int(v));
                }
            } else if let Ok(v) = raw.parse::<u64>() {
                return Ok(JsonNumber::Uint(v));
            }
        }

        let f = raw
            .parse::<f64>()
            .map_err(|_| JsonError(format!("invalid JSON number `{raw}`")))?;
        if !f.is_finite() {
            return Err(JsonError(format!("non-finite JSON number `{raw}`")));
        }
        Ok(JsonNumber::Float(f))
    }
}

#[cfg(test)]
mod tests {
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
}
