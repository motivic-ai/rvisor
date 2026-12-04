use super::types::ApiClientError;

// ===========================================================================
// 9. Strict Pure-Std RFC 4648 Base64 Codec
// ===========================================================================

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` into standard RFC 4648 padded Base64.
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Strictly decode standard RFC 4648 padded Base64.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, ApiClientError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(ApiClientError::InvalidResponse(
            "base64 length is not a multiple of 4".into(),
        ));
    }

    let decode_val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    let num_chunks = chunks.len();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == num_chunks;
        let v0 = decode_val(chunk[0])
            .ok_or_else(|| ApiClientError::InvalidResponse("invalid base64 character".into()))?;
        let v1 = decode_val(chunk[1])
            .ok_or_else(|| ApiClientError::InvalidResponse("invalid base64 character".into()))?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (v1 & 0x0f) != 0 {
                    return Err(ApiClientError::InvalidResponse(
                        "non-canonical base64 padding bits".into(),
                    ));
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
            }
            (c2, b'=') if is_last => {
                let v2 = decode_val(c2).ok_or_else(|| {
                    ApiClientError::InvalidResponse("invalid base64 character".into())
                })?;
                if (v2 & 0x03) != 0 {
                    return Err(ApiClientError::InvalidResponse(
                        "non-canonical base64 padding bits".into(),
                    ));
                }
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            }
            (c2, c3) => {
                let v2 = decode_val(c2).ok_or_else(|| {
                    ApiClientError::InvalidResponse("invalid base64 character".into())
                })?;
                let v3 = decode_val(c3).ok_or_else(|| {
                    ApiClientError::InvalidResponse("invalid base64 character".into())
                })?;
                out.push(((v0 << 2) | (v1 >> 4)) as u8);
                out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }

    Ok(out)
}

// ===========================================================================
// 10. Strict Pure-Std RFC 8259 JSON Parser & Serializer
// ===========================================================================

pub(crate) mod json {
    use std::collections::BTreeMap;
    use std::fmt::Write as _;

    use super::ApiClientError;

    const MAX_DEPTH: usize = 64;

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum JsonNumber {
        Uint(u64),
        Int(i64),
        /// Any other literal, an integer outside both ranges included; infinite beyond `f64`.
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
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) enum JsonValue {
        Null,
        Bool(bool),
        Number(JsonNumber),
        String(String),
        Array(Vec<JsonValue>),
        Object(BTreeMap<String, JsonValue>),
    }

    impl JsonValue {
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

        pub(crate) fn as_str(&self) -> Option<&str> {
            match self {
                Self::String(s) => Some(s.as_str()),
                _ => None,
            }
        }

        pub(crate) fn as_array(&self) -> Option<&[JsonValue]> {
            match self {
                Self::Array(arr) => Some(arr.as_slice()),
                _ => None,
            }
        }

        pub(crate) fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
            match self {
                Self::Object(obj) => Some(obj),
                _ => None,
            }
        }

        pub(crate) fn to_json_string(&self) -> String {
            let mut out = String::new();
            write_value(self, &mut out);
            out
        }
    }

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Result<JsonValue, ApiClientError> {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            ApiClientError::InvalidResponse("JSON payload is not valid UTF-8".into())
        })?;
        let mut parser = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        parser.skip_ws();
        let val = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(ApiClientError::InvalidResponse(format!(
                "trailing bytes after JSON value at byte {}",
                parser.pos
            )));
        }
        Ok(val)
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> Parser<'a> {
        fn err(&self, msg: impl Into<String>) -> ApiClientError {
            ApiClientError::InvalidResponse(format!(
                "JSON error at byte {}: {}",
                self.pos,
                msg.into()
            ))
        }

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

        fn parse_value(&mut self, depth: usize) -> Result<JsonValue, ApiClientError> {
            if depth > MAX_DEPTH {
                return Err(self.err("JSON nesting depth exceeded"));
            }
            self.skip_ws();
            let Some(b) = self.peek() else {
                return Err(self.err("unexpected end of JSON input"));
            };
            match b {
                b'n' => {
                    self.expect_bytes(b"null")?;
                    Ok(JsonValue::Null)
                }
                b't' => {
                    self.expect_bytes(b"true")?;
                    Ok(JsonValue::Bool(true))
                }
                b'f' => {
                    self.expect_bytes(b"false")?;
                    Ok(JsonValue::Bool(false))
                }
                b'"' => self.parse_string().map(JsonValue::String),
                b'[' => self.parse_array(depth + 1),
                b'{' => self.parse_object(depth + 1),
                b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
                _ => Err(self.err(format!("unexpected byte 0x{b:02x}"))),
            }
        }

        fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), ApiClientError> {
            if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
                self.pos += expected.len();
                Ok(())
            } else {
                Err(self.err("unexpected literal token"))
            }
        }

        fn parse_array(&mut self, depth: usize) -> Result<JsonValue, ApiClientError> {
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
                    }
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(JsonValue::Array(items));
                    }
                    _ => return Err(self.err("expected `,` or `]` in array")),
                }
            }
        }

        fn parse_object(&mut self, depth: usize) -> Result<JsonValue, ApiClientError> {
            self.pos += 1; // '{'
            self.skip_ws();
            let mut map = BTreeMap::new();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(JsonValue::Object(map));
            }
            loop {
                self.skip_ws();
                if self.peek() != Some(b'"') {
                    return Err(self.err("expected string key in object"));
                }
                let key = self.parse_string()?;
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return Err(self.err("expected `:` after object key"));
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
                    _ => return Err(self.err("expected `,` or `}` in object")),
                }
            }
        }

        fn parse_string(&mut self) -> Result<String, ApiClientError> {
            self.pos += 1; // opening '"'
            let mut out = String::new();
            while let Some(b) = self.peek() {
                match b {
                    b'"' => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    b'\\' => {
                        self.pos += 1;
                        let Some(esc) = self.peek() else {
                            return Err(self.err("unterminated string escape"));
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
                                let code_unit = self.parse_hex4()?;
                                if (0xD800..=0xDBFF).contains(&code_unit) {
                                    // High surrogate must be followed by \uXXXX low surrogate.
                                    self.expect_bytes(b"\\u")?;
                                    let low = self.parse_hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&low) {
                                        return Err(self.err("invalid UTF-16 low surrogate"));
                                    }
                                    let scalar = 0x10000
                                        + ((u32::from(code_unit - 0xD800)) << 10)
                                        + u32::from(low - 0xDC00);
                                    let ch = char::from_u32(scalar)
                                        .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                                    out.push(ch);
                                } else if (0xDC00..=0xDFFF).contains(&code_unit) {
                                    return Err(self.err("unpaired UTF-16 low surrogate"));
                                } else {
                                    let ch = char::from_u32(u32::from(code_unit))
                                        .ok_or_else(|| self.err("invalid Unicode scalar"))?;
                                    out.push(ch);
                                }
                            }
                            _ => return Err(self.err("invalid escape sequence in JSON string")),
                        }
                    }
                    0x00..=0x1F => {
                        return Err(self.err("unescaped control character in JSON string"));
                    }
                    _ => {
                        // Copy valid UTF-8 chunk directly up to next quote, backslash, or control char.
                        let start = self.pos;
                        while let Some(c) = self.peek() {
                            if c == b'"' || c == b'\\' || c < 0x20 {
                                break;
                            }
                            self.pos += 1;
                        }
                        let s = std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|_| self.err("invalid UTF-8 slice in JSON string"))?;
                        out.push_str(s);
                    }
                }
            }
            Err(self.err("unterminated JSON string"))
        }

        fn parse_hex4(&mut self) -> Result<u16, ApiClientError> {
            let slice = self
                .bytes
                .get(self.pos..self.pos + 4)
                .ok_or_else(|| self.err("truncated \\uXXXX escape"))?;
            if !slice.iter().all(u8::is_ascii_hexdigit) {
                return Err(self.err("invalid hex in \\uXXXX escape"));
            }
            let hex =
                std::str::from_utf8(slice).map_err(|_| self.err("non-ASCII \\uXXXX escape"))?;
            let v = u16::from_str_radix(hex, 16)
                .map_err(|_| self.err("invalid hex in \\uXXXX escape"))?;
            self.pos += 4;
            Ok(v)
        }

        fn parse_number(&mut self) -> Result<JsonNumber, ApiClientError> {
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
                    if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        return Err(self.err("leading zeros not allowed in JSON numbers"));
                    }
                }
                Some(b'1'..=b'9') => {
                    self.pos += 1;
                    while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                        self.pos += 1;
                    }
                }
                _ => return Err(self.err("invalid JSON number")),
            }

            let mut is_float = false;
            if self.peek() == Some(b'.') {
                is_float = true;
                self.pos += 1;
                if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("missing fractional digits in JSON number"));
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                is_float = true;
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err(self.err("missing exponent digits in JSON number"));
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }

            let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                .map_err(|_| self.err("invalid UTF-8 in number"))?;
            // Range is the accessor's business, so a number no caller reads cannot fail a body.
            let exact = if is_float {
                None
            } else if negative {
                raw.parse().ok().map(JsonNumber::Int)
            } else {
                raw.parse().ok().map(JsonNumber::Uint)
            };
            match exact {
                Some(number) => Ok(number),
                None => raw
                    .parse()
                    .map(JsonNumber::Float)
                    .map_err(|_| self.err("invalid float")),
            }
        }
    }

    fn write_value(val: &JsonValue, out: &mut String) {
        match val {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Number(JsonNumber::Uint(u)) => {
                let _ = write!(out, "{u}");
            }
            JsonValue::Number(JsonNumber::Int(i)) => {
                let _ = write!(out, "{i}");
            }
            JsonValue::Number(JsonNumber::Float(f)) => {
                let _ = write!(out, "{f}");
            }
            JsonValue::String(s) => write_escaped_str(s, out),
            JsonValue::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_value(item, out);
                }
                out.push(']');
            }
            JsonValue::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_escaped_str(k, out);
                    out.push(':');
                    write_value(v, out);
                }
                out.push('}');
            }
        }
    }

    fn write_escaped_str(s: &str, out: &mut String) {
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000C}' => out.push_str("\\f"),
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
}
