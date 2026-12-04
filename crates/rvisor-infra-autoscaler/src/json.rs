//! Minimal, zero-dependency, `#![forbid(unsafe_code)]` RFC 8259 JSON and RFC 3339 timestamp parser.
//!
//! Used by [`crate::cloud::AwsDriver`] to parse IMDSv2 metadata payloads, EventBridge events,
//! and EC2 API responses without introducing external dependencies.

use std::collections::BTreeMap;

use crate::error::AutoscalerError;

const MAX_JSON_DEPTH: usize = 64;

/// Exact IEEE-754 value `2^64` (`18446744073709551616.0`); any `f64 >=` this value overflows `u64`.
const U64_UPPER_BOUND_EXCLUSIVE: f64 = 18_446_744_073_709_551_616.0;

/// Parsed RFC 8259 JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    /// Exact unsigned 64-bit integer parsed directly from a non-negative integer literal
    /// (preserves full 64-bit precision for IDs and timestamps above `2^53`).
    Uint(u64),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    /// Return this value as a JSON object map.
    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    /// Return this value as a string slice.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Return this value as a JSON array slice.
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(arr) => Some(arr.as_slice()),
            _ => None,
        }
    }

    /// Return this value as a boolean.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Return this value as a `u64` if it is a non-negative finite integer strictly below `2^64`.
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Uint(u) => Some(*u),
            Self::Number(n)
                if n.is_finite()
                    && *n >= 0.0
                    && *n < U64_UPPER_BOUND_EXCLUSIVE
                    && n.fract() == 0.0 =>
            {
                Some(*n as u64)
            }
            _ => None,
        }
    }

    /// Return this value as an exact `u64` only when parsed from an unrounded integer literal.
    pub fn as_u64_exact(&self) -> Option<u64> {
        match self {
            Self::Uint(u) => Some(*u),
            _ => None,
        }
    }

    /// Return this value as an `f64` if numeric.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Uint(u) => Some(*u as f64),
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Look up a field on a JSON object.
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object()?.get(key)
    }

    /// Look up a required string field on a JSON object.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }
}

/// Parse a complete RFC 8259 JSON document using the default nesting depth limit (`64`).
pub fn parse_json(input: &str) -> Result<JsonValue, AutoscalerError> {
    parse_json_with_max_depth(input, MAX_JSON_DEPTH)
}

/// Parse a complete RFC 8259 JSON document with a custom maximum nesting depth.
pub fn parse_json_with_max_depth(
    input: &str,
    max_depth: usize,
) -> Result<JsonValue, AutoscalerError> {
    let mut parser = JsonParser {
        src: input,
        bytes: input.as_bytes(),
        pos: 0,
        max_depth,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(AutoscalerError::Parse(format!(
            "unexpected trailing JSON bytes at offset {}",
            parser.pos
        )));
    }
    Ok(value)
}

/// Escape a string as a JSON string literal (including surrounding quotes).
pub fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    max_depth: usize,
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, AutoscalerError> {
        if depth > self.max_depth {
            return Err(AutoscalerError::Parse(
                "JSON nesting depth limit exceeded".to_owned(),
            ));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(AutoscalerError::Parse(
                "unexpected end of JSON input".to_owned(),
            ));
        };
        match b {
            b'n' => self.parse_literal(b"null", JsonValue::Null),
            b't' => self.parse_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.parse_literal(b"false", JsonValue::Bool(false)),
            b'"' => self.parse_string().map(JsonValue::String),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(AutoscalerError::Parse(format!(
                "unexpected JSON byte 0x{other:02x} at offset {}",
                self.pos
            ))),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, AutoscalerError> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(AutoscalerError::Parse(format!(
                "invalid JSON literal at offset {}",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String, AutoscalerError> {
        if self.peek() != Some(b'"') {
            return Err(AutoscalerError::Parse(format!(
                "expected '\"' at offset {}",
                self.pos
            )));
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            // Bulk-copy contiguous unescaped UTF-8 runs in O(N) total time.
            // Because `self.src` is already valid UTF-8 and `"`, `\`, and `0x00..=0x1F`
            // are single-byte ASCII delimiters, both `run_start` and `self.pos` are
            // guaranteed UTF-8 character boundaries.
            let run_start = self.pos;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            if self.pos > run_start {
                out.push_str(&self.src[run_start..self.pos]);
            }

            let Some(b) = self.peek() else {
                return Err(AutoscalerError::Parse(
                    "unterminated JSON string".to_owned(),
                ));
            };
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(AutoscalerError::Parse(
                            "unterminated JSON string escape".to_owned(),
                        ));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                    return Err(AutoscalerError::Parse(
                                        "missing low surrogate in JSON string".to_owned(),
                                    ));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(AutoscalerError::Parse(
                                        "invalid low surrogate in JSON string".to_owned(),
                                    ));
                                }
                                let scalar = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                let ch = char::from_u32(scalar).ok_or_else(|| {
                                    AutoscalerError::Parse(
                                        "invalid Unicode scalar in JSON string".to_owned(),
                                    )
                                })?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(AutoscalerError::Parse(
                                    "unexpected lone low surrogate in JSON string".to_owned(),
                                ));
                            } else {
                                let ch = char::from_u32(code as u32).ok_or_else(|| {
                                    AutoscalerError::Parse(
                                        "invalid Unicode escape in JSON string".to_owned(),
                                    )
                                })?;
                                out.push(ch);
                            }
                        }
                        other => {
                            return Err(AutoscalerError::Parse(format!(
                                "invalid JSON escape '\\{}' at offset {}",
                                other as char, self.pos
                            )));
                        }
                    }
                }
                0x00..=0x1F => {
                    return Err(AutoscalerError::Parse(format!(
                        "unescaped control character in JSON string at offset {}",
                        self.pos
                    )));
                }
                _ => unreachable!("bulk run stops only on '\"', '\\\\', or 0x00..=0x1F"),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, AutoscalerError> {
        let slice = self.bytes.get(self.pos..self.pos + 4).ok_or_else(|| {
            AutoscalerError::Parse("truncated \\uXXXX escape in JSON string".to_owned())
        })?;
        self.pos += 4;
        if !slice.iter().all(u8::is_ascii_hexdigit) {
            return Err(AutoscalerError::Parse(
                "invalid hex digits in \\uXXXX escape".to_owned(),
            ));
        }
        let mut val = 0u16;
        for &b in slice {
            let nibble = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a') + 10,
                b'A'..=b'F' => u16::from(b - b'A') + 10,
                _ => unreachable!("verified ascii hexdigit"),
            };
            val = (val << 4) | nibble;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue, AutoscalerError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(AutoscalerError::Parse(format!(
                    "invalid JSON number at offset {start}"
                )));
            }
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(AutoscalerError::Parse(format!(
                    "missing fractional digits in JSON number at offset {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(AutoscalerError::Parse(format!(
                    "missing exponent digits in JSON number at offset {}",
                    self.pos
                )));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = &self.src[start..self.pos];
        // Preserve exact 64-bit precision for non-negative integer literals.
        if !s.starts_with('-')
            && !s.contains('.')
            && !s.contains('e')
            && !s.contains('E')
            && let Ok(u) = s.parse::<u64>()
        {
            return Ok(JsonValue::Uint(u));
        }
        let num: f64 = s
            .parse()
            .map_err(|_| AutoscalerError::Parse(format!("invalid JSON number `{s}`")))?;
        if !num.is_finite() {
            return Err(AutoscalerError::Parse(format!(
                "non-finite JSON number `{s}`"
            )));
        }
        Ok(JsonValue::Number(num))
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, AutoscalerError> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(AutoscalerError::Parse(format!(
                        "expected ',' or ']' in JSON array at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, AutoscalerError> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(AutoscalerError::Parse(format!(
                    "expected ':' after JSON object key at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let value = self.parse_value(depth)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => {
                    return Err(AutoscalerError::Parse(format!(
                        "expected ',' or '}}' in JSON object at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }
}

/// Parse an RFC 3339 timestamp (e.g. `"2026-11-29T03:05:00Z"` or `"2026-11-29T03:05:00.250+00:00"`)
/// into Unix epoch milliseconds.
///
/// Operates exclusively on `&[u8]` slices so arbitrary multi-byte UTF-8 input can never panic.
pub fn parse_rfc3339_unix_ms(input: &str) -> Result<u64, AutoscalerError> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return Err(AutoscalerError::Parse(format!(
            "RFC 3339 timestamp too short: `{input}`"
        )));
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(AutoscalerError::Parse(format!(
            "malformed RFC 3339 timestamp: `{input}`"
        )));
    }

    let year = parse_ascii_digits(&bytes[0..4], "year")? as i64;
    let month = parse_ascii_digits(&bytes[5..7], "month")?;
    let day = parse_ascii_digits(&bytes[8..10], "day")?;
    let hour = parse_ascii_digits(&bytes[11..13], "hour")? as i64;
    let minute = parse_ascii_digits(&bytes[14..16], "minute")? as i64;
    let second = parse_ascii_digits(&bytes[17..19], "second")? as i64;

    if !(1..=12).contains(&month) {
        return Err(AutoscalerError::Parse(format!(
            "invalid RFC 3339 month {month} in `{input}`"
        )));
    }
    let max_day = days_in_month(year, month);
    if day < 1 || day > max_day {
        return Err(AutoscalerError::Parse(format!(
            "invalid RFC 3339 day {day} for {year:04}-{month:02} in `{input}`"
        )));
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return Err(AutoscalerError::Parse(format!(
            "invalid RFC 3339 time in `{input}`"
        )));
    }
    // Clamp leap second 60 -> 59 (standard POSIX/Unix millisecond mapping).
    let clamped_sec = second.min(59);

    let mut idx = 19usize;
    let mut millis: i64 = 0;
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        let frac_start = idx;
        while matches!(bytes.get(idx), Some(b'0'..=b'9')) {
            idx += 1;
        }
        let frac_len = idx - frac_start;
        if frac_len == 0 {
            return Err(AutoscalerError::Parse(format!(
                "empty fractional seconds in RFC 3339 timestamp `{input}`"
            )));
        }
        // Take up to first 3 fractional digits, right-padded with zeros to milliseconds.
        let mut scale = 100i64;
        for &d in &bytes[frac_start..frac_start + frac_len.min(3)] {
            millis += i64::from(d - b'0') * scale;
            scale /= 10;
        }
    }

    let tz_offset_secs: i64 = match bytes.get(idx) {
        Some(b'Z' | b'z') => {
            if idx + 1 != bytes.len() {
                return Err(AutoscalerError::Parse(format!(
                    "trailing characters after 'Z' in RFC 3339 timestamp `{input}`"
                )));
            }
            0
        }
        Some(sign @ (b'+' | b'-')) => {
            if idx + 6 != bytes.len() || bytes[idx + 3] != b':' {
                return Err(AutoscalerError::Parse(format!(
                    "malformed timezone offset in RFC 3339 timestamp `{input}`"
                )));
            }
            let tz_h = parse_ascii_digits(&bytes[idx + 1..idx + 3], "tz_hour")? as i64;
            let tz_m = parse_ascii_digits(&bytes[idx + 4..idx + 6], "tz_minute")? as i64;
            if tz_h > 23 || tz_m > 59 {
                return Err(AutoscalerError::Parse(format!(
                    "out-of-range timezone offset in RFC 3339 timestamp `{input}`"
                )));
            }
            let abs_secs = tz_h * 3600 + tz_m * 60;
            if *sign == b'+' { abs_secs } else { -abs_secs }
        }
        _ => {
            return Err(AutoscalerError::Parse(format!(
                "missing timezone designator in RFC 3339 timestamp `{input}`"
            )));
        }
    };

    let days = days_from_civil(year, month as i64, day as i64);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + clamped_sec - tz_offset_secs;
    if secs < 0 {
        return Err(AutoscalerError::Parse(format!(
            "pre-epoch RFC 3339 timestamp `{input}` is not supported"
        )));
    }
    let total_ms = (secs as u64)
        .checked_mul(1000)
        .and_then(|v| v.checked_add(millis as u64))
        .ok_or_else(|| AutoscalerError::Parse(format!("RFC 3339 timestamp overflow: `{input}`")))?;
    Ok(total_ms)
}

/// Format Unix epoch milliseconds as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ` or with `.mmmZ`).
pub fn format_rfc3339_unix_ms(unix_ms: u64) -> String {
    let total_secs = (unix_ms / 1000) as i64;
    let millis = unix_ms % 1000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    if millis == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
    }
}

fn parse_ascii_digits(slice: &[u8], field: &'static str) -> Result<u32, AutoscalerError> {
    if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
        return Err(AutoscalerError::Parse(format!(
            "non-digit byte in RFC 3339 {field}"
        )));
    }
    let mut acc = 0u32;
    for &b in slice {
        acc = acc
            .checked_mul(10)
            .and_then(|v| v.checked_add(u32::from(b - b'0')))
            .ok_or_else(|| AutoscalerError::Parse(format!("overflow in RFC 3339 {field}")))?;
    }
    Ok(acc)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Howard Hinnant's civil-date to days-since-1970-01-01 algorithm.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's days-since-1970-01-01 to civil-date algorithm.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_imds_and_eventbridge_json() {
        let doc = parse_json(
            r#"{"action": "terminate", "time": "2026-11-29T03:05:00Z", "nested": [1, true, null, "a\nb", "café"]}"#,
        )
        .expect("parse valid json");
        assert_eq!(doc.get_str("action"), Some("terminate"));
        assert_eq!(doc.get_str("time"), Some("2026-11-29T03:05:00Z"));
        let arr = doc.get("nested").and_then(JsonValue::as_array).unwrap();
        assert_eq!(arr.len(), 5);
        assert_eq!(arr[0].as_u64(), Some(1));
        assert_eq!(arr[1].as_bool(), Some(true));
        assert_eq!(arr[2], JsonValue::Null);
        assert_eq!(arr[3].as_str(), Some("a\nb"));
        assert_eq!(arr[4].as_str(), Some("café"));
    }

    #[test]
    fn rejects_plus_in_unicode_escape_and_overflowing_u64() {
        assert!(parse_json(r#""\u+041""#).is_err());
        assert!(parse_json(r#""\u-041""#).is_err());
        let huge = parse_json("1e30").unwrap();
        assert_eq!(huge.as_u64(), None);
        let two_64 = parse_json("18446744073709551616").unwrap();
        assert_eq!(two_64.as_u64(), None);
    }

    #[test]
    fn rfc3339_roundtrip_offsets_and_utf8_safety() {
        assert_eq!(parse_rfc3339_unix_ms("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(
            parse_rfc3339_unix_ms("2024-02-29T12:30:45.500Z").unwrap(),
            1_709_209_845_500
        );
        // Same instant with -05:00 offset
        assert_eq!(
            parse_rfc3339_unix_ms("2024-02-29T07:30:45.5-05:00").unwrap(),
            1_709_209_845_500
        );
        assert_eq!(
            format_rfc3339_unix_ms(1_709_209_845_500),
            "2024-02-29T12:30:45.500Z"
        );
        // Invalid leap day in non-leap year rejected
        assert!(parse_rfc3339_unix_ms("2025-02-29T00:00:00Z").is_err());
        // Multi-byte UTF-8 inside digit slices must return Err without panicking (B4).
        assert!(parse_rfc3339_unix_ms("2026-11-29T03:05:0\u{00e9}Z").is_err());
        assert!(parse_rfc3339_unix_ms("2026-11-29T03:05:00+0\u{00e9}:00").is_err());
    }
}
