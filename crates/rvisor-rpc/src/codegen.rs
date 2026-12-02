//! Zero-dependency single-source schema code generator for `rvisor-rpc` (`RVRP`).
//!
//! Reads a schema file (e.g. `schema/rvisor_edge.toml`) and emits:
//! 1. Rust wire types + typed client (`emit_rust`, `emit_rust_with_wire_path`)
//! 2. Zero-dependency pure-Python 3.10+ typed stubs (`emit_python`)
//!
//! Wire format invariant (forward/backward compatibility):
//! Every encoded message starts with a `u32` LE `body_len` followed by fixed-order
//! fields. Older decoders read the prefix they understand and advance cleanly past
//! any unknown trailing bytes inside `body_len`.

use std::fmt::Write as _;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Schema {
    pub service_name: String,
    pub protocol_version: u16,
    pub min_protocol_version: u16,
    pub enums: Vec<EnumDef>,
    pub messages: Vec<MessageDef>,
    pub methods: Vec<MethodDef>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnumDef {
    pub name: String,
    pub variants: Vec<(String, u8)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldDef {
    pub name: String,
    pub ty: String,
    pub doc: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodDef {
    pub id: u16,
    pub name: String,
    pub request: String,
    pub response: String,
    pub kind: String,
}

/// Parse a `rvisor-rpc` TOML schema without external dependencies.
pub fn parse_schema(raw: &str) -> Result<Schema, String> {
    let mut service_name = String::from("Service");
    let mut protocol_version = 2u16;
    let mut min_protocol_version = 1u16;
    let mut enums = Vec::new();
    let mut messages = Vec::new();
    let mut methods = Vec::new();

    enum Section {
        None,
        Service,
        Enum(EnumDef),
        Message(MessageDef),
        Method(MethodDef),
    }

    let flush = |sec: Section,
                 enums: &mut Vec<EnumDef>,
                 messages: &mut Vec<MessageDef>,
                 methods: &mut Vec<MethodDef>| {
        match sec {
            Section::Enum(e) => enums.push(e),
            Section::Message(m) => messages.push(m),
            Section::Method(m) => methods.push(m),
            Section::None | Section::Service => {}
        }
    };

    let mut cur = Section::None;
    for raw_line in raw.lines() {
        let (line, comment) = raw_line.split_once('#').unwrap_or((raw_line, ""));
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "[service]" {
            flush(cur, &mut enums, &mut messages, &mut methods);
            cur = Section::Service;
            continue;
        }
        if line == "[[enum]]" {
            flush(cur, &mut enums, &mut messages, &mut methods);
            cur = Section::Enum(EnumDef {
                name: String::new(),
                variants: Vec::new(),
            });
            continue;
        }
        if line == "[[message]]" {
            flush(cur, &mut enums, &mut messages, &mut methods);
            cur = Section::Message(MessageDef {
                name: String::new(),
                fields: Vec::new(),
            });
            continue;
        }
        if line == "[[method]]" {
            flush(cur, &mut enums, &mut messages, &mut methods);
            cur = Section::Method(MethodDef {
                id: 0,
                name: String::new(),
                request: String::new(),
                response: String::new(),
                kind: "unary".to_owned(),
            });
            continue;
        }

        match &mut cur {
            Section::Service => {
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "name" => service_name = unquote(v)?,
                        "protocol_version" => {
                            protocol_version = v.parse().map_err(|e| format!("{e}"))?
                        }
                        "min_protocol_version" => {
                            min_protocol_version = v.parse().map_err(|e| format!("{e}"))?
                        }
                        _ => {}
                    }
                }
            }
            Section::Enum(e) => {
                if line.starts_with('{') {
                    let (n, val) = parse_inline_variant(line)?;
                    e.variants.push((n, val));
                } else if let Some((k, v)) = line.split_once('=')
                    && k.trim() == "name"
                {
                    e.name = unquote(v.trim())?;
                }
            }
            Section::Message(m) => {
                if line.starts_with('{') {
                    let (name, ty) = parse_inline_field(line)?;
                    let doc = (!comment.trim().is_empty()).then(|| comment.trim().to_owned());
                    m.fields.push(FieldDef { name, ty, doc });
                } else if let Some((k, v)) = line.split_once('=')
                    && k.trim() == "name"
                {
                    m.name = unquote(v.trim())?;
                }
            }
            Section::Method(m) => {
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "id" => m.id = v.parse().map_err(|e| format!("{e}"))?,
                        "name" => m.name = unquote(v)?,
                        "request" => m.request = unquote(v)?,
                        "response" => m.response = unquote(v)?,
                        "kind" => m.kind = unquote(v)?,
                        _ => {}
                    }
                }
            }
            Section::None => {}
        }
    }
    flush(cur, &mut enums, &mut messages, &mut methods);

    let mut seen_ids = std::collections::HashSet::new();
    for m in &methods {
        if m.id == 0 {
            return Err(format!("method `{}` must have non-zero id", m.name));
        }
        if !seen_ids.insert(m.id) {
            return Err(format!(
                "duplicate method id {} for method `{}`",
                m.id, m.name
            ));
        }
    }

    Ok(Schema {
        service_name,
        protocol_version,
        min_protocol_version,
        enums,
        messages,
        methods,
    })
}

fn unquote(s: &str) -> Result<String, String> {
    let s = s.trim().trim_end_matches(',').trim();
    s.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("expected quoted string, got `{s}`"))
}

fn parse_inline_variant(line: &str) -> Result<(String, u8), String> {
    let inner = line
        .trim()
        .trim_end_matches(',')
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| format!("bad variant table: {line}"))?;
    let mut name = String::new();
    let mut value = 0u8;
    for part in inner.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "name" => name = unquote(v)?,
            "value" => value = v.trim().parse().map_err(|e| format!("{e}"))?,
            _ => {}
        }
    }
    Ok((name, value))
}

fn parse_inline_field(line: &str) -> Result<(String, String), String> {
    let inner = line
        .trim()
        .trim_end_matches(',')
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| format!("bad field table: {line}"))?;
    let mut name = String::new();
    let mut ty = String::new();
    for part in inner.split(',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "name" => name = unquote(v)?,
            "ty" => ty = unquote(v)?,
            _ => {}
        }
    }
    Ok((name, ty))
}

fn to_snake(name: &str) -> String {
    let mut out = String::new();
    for (idx, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_enum(schema: &Schema, ty: &str) -> bool {
    schema.enums.iter().any(|e| e.name == ty)
}

fn is_message(schema: &Schema, ty: &str) -> bool {
    schema.messages.iter().any(|m| m.name == ty)
}

fn rust_type(ty: &str) -> String {
    match ty {
        "bool" => "bool".to_owned(),
        "u8" => "u8".to_owned(),
        "u16" => "u16".to_owned(),
        "u32" => "u32".to_owned(),
        "u64" => "u64".to_owned(),
        "u128" => "u128".to_owned(),
        "i32" => "i32".to_owned(),
        "i64" => "i64".to_owned(),
        "bytes16" => "[u8; 16]".to_owned(),
        "bytes32" => "[u8; 32]".to_owned(),
        "string" => "String".to_owned(),
        "bytes" => "Vec<u8>".to_owned(),
        other => {
            if let Some(inner) = other
                .strip_prefix("list<")
                .and_then(|s| s.strip_suffix('>'))
            {
                format!("Vec<{}>", rust_type(inner))
            } else {
                other.to_owned()
            }
        }
    }
}

/// Emit Rust wire types + typed client using `crate::wire`.
pub fn emit_rust(schema: &Schema) -> String {
    emit_rust_with_wire_path(schema, "crate::wire")
}

/// Emit Rust wire types + typed client importing primitives from `wire_path`
/// (e.g. `crate::wire` inside `rvisor-rpc`, or `rvisor_rpc::wire` in downstream crates).
pub fn emit_rust_with_wire_path(schema: &Schema, wire_path: &str) -> String {
    let mut out = String::new();
    out.push_str("// @generated by rvrpc-codegen — DO NOT EDIT.\n");
    out.push_str("#![allow(dead_code, clippy::all)]\n\n");
    let _ = writeln!(
        out,
        "use {wire_path}::{{CallOptions, ClientConn, ClientStream, RpcError, WireCursor}};\n"
    );
    let _ = writeln!(
        out,
        "pub const SCHEMA_PROTOCOL_VERSION: u16 = {};",
        schema.protocol_version
    );
    let _ = writeln!(
        out,
        "pub const SCHEMA_MIN_PROTOCOL_VERSION: u16 = {};\n",
        schema.min_protocol_version
    );

    for en in &schema.enums {
        let _ = writeln!(out, "#[derive(Copy, Clone, Debug, Eq, PartialEq)]");
        let _ = writeln!(out, "#[repr(u8)]");
        let _ = writeln!(out, "pub enum {} {{", en.name);
        for (vname, vval) in &en.variants {
            let _ = writeln!(out, "    {vname} = {vval},");
        }
        out.push_str("}\n\n");
        let _ = writeln!(out, "impl {} {{", en.name);
        out.push_str("    pub fn from_u8(v: u8) -> Result<Self, RpcError> {\n        match v {\n");
        for (vname, vval) in &en.variants {
            let _ = writeln!(out, "            {vval} => Ok(Self::{vname}),");
        }
        let _ = writeln!(
            out,
            "            other => Err(RpcError::protocol(format!(\n                \"invalid {} discriminant {{other}}\"\n            ))),\n        }}\n    }}\n}}\n",
            en.name
        );
    }

    for msg in &schema.messages {
        let _ = writeln!(out, "#[derive(Clone, Debug, Eq, PartialEq)]");
        let _ = writeln!(out, "pub struct {} {{", msg.name);
        for f in &msg.fields {
            if let Some(doc) = &f.doc {
                let _ = writeln!(out, "    /// {doc}");
            }
            let _ = writeln!(out, "    pub {}: {},", f.name, rust_type(&f.ty));
        }
        out.push_str("}\n\n");

        let _ = writeln!(out, "impl {} {{", msg.name);
        out.push_str("    pub fn encode_into(&self, out: &mut Vec<u8>) {\n");
        out.push_str("        let len_pos = out.len();\n");
        out.push_str("        out.extend_from_slice(&0u32.to_le_bytes());\n");
        out.push_str("        let body_start = out.len();\n");
        for f in &msg.fields {
            emit_rust_encode_field(&mut out, schema, f);
        }
        out.push_str("        let body_len = (out.len() - body_start) as u32;\n");
        out.push_str(
            "        out[len_pos..len_pos + 4].copy_from_slice(&body_len.to_le_bytes());\n",
        );
        out.push_str("    }\n\n");

        out.push_str("    pub fn encode(&self) -> Vec<u8> {\n");
        out.push_str("        let mut out = Vec::with_capacity(128);\n");
        out.push_str("        self.encode_into(&mut out);\n");
        out.push_str("        out\n    }\n\n");

        out.push_str(
            "    pub fn decode_from(cur: &mut WireCursor<'_>) -> Result<Self, RpcError> {\n",
        );
        out.push_str("        let body_len = cur.read_u32()? as usize;\n");
        out.push_str("        let body = cur.read_slice(body_len)?;\n");
        out.push_str("        let mut sub = WireCursor::new(body);\n");
        for f in &msg.fields {
            emit_rust_decode_field(&mut out, schema, f);
        }
        out.push_str(
            "        // Forward-compatibility: unknown trailing bytes inside body_len are ignored.\n",
        );
        let inline_fields: String = msg
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if msg.fields.len() <= 2 && inline_fields.len() <= 18 {
            let _ = writeln!(out, "        Ok(Self {{ {inline_fields} }})\n    }}\n");
        } else {
            out.push_str("        Ok(Self {\n");
            for f in &msg.fields {
                let _ = writeln!(out, "            {},", f.name);
            }
            out.push_str("        })\n    }\n\n");
        }

        out.push_str("    pub fn decode(bytes: &[u8]) -> Result<Self, RpcError> {\n");
        out.push_str("        let mut cur = WireCursor::new(bytes);\n");
        out.push_str("        Self::decode_from(&mut cur)\n    }\n");
        out.push_str("}\n\n");
    }

    for m in &schema.methods {
        let _ = writeln!(
            out,
            "pub const METHOD_{}: u16 = {};",
            to_snake(&m.name).to_ascii_uppercase(),
            m.id
        );
    }
    out.push('\n');

    let _ = writeln!(out, "pub struct {}Client {{", schema.service_name);
    out.push_str("    conn: ClientConn,\n}\n\n");
    let _ = writeln!(out, "impl {}Client {{", schema.service_name);
    out.push_str("    pub fn new(conn: ClientConn) -> Self {\n        Self { conn }\n    }\n");
    out.push_str("    pub fn conn(&self) -> &ClientConn {\n        &self.conn\n    }\n");
    for m in &schema.methods {
        let fn_name = to_snake(&m.name);
        let const_name = format!("METHOD_{}", fn_name.to_ascii_uppercase());
        if m.kind == "unary" {
            let _ = writeln!(out, "    pub fn {fn_name}(");
            let _ = writeln!(out, "        &self,");
            let _ = writeln!(out, "        req: &{},", m.request);
            let _ = writeln!(out, "        opts: &CallOptions,");
            let _ = writeln!(out, "    ) -> Result<{}, RpcError> {{", m.response);
            let _ = writeln!(out, "        let raw = self");
            let _ = writeln!(out, "            .conn");
            let _ = writeln!(
                out,
                "            .call_unary({const_name}, &req.encode(), opts)?;"
            );
            let _ = writeln!(out, "        {}::decode(&raw)", m.response);
            out.push_str("    }\n");
        } else {
            let _ = writeln!(
                out,
                "    pub fn open_{fn_name}(&self, opts: &CallOptions) -> Result<ClientStream, RpcError> {{"
            );
            let _ = writeln!(out, "        self.conn.open_stream({const_name}, opts)");
            out.push_str("    }\n");
        }
    }
    out.push_str("}\n");
    out
}

fn emit_rust_encode_field(out: &mut String, schema: &Schema, f: &FieldDef) {
    let n = &f.name;
    match f.ty.as_str() {
        "bool" => {
            let _ = writeln!(out, "        out.push(u8::from(self.{n}));");
        }
        "u8" => {
            let _ = writeln!(out, "        out.push(self.{n});");
        }
        "u16" | "u32" | "u64" | "u128" | "i32" | "i64" => {
            let _ = writeln!(
                out,
                "        out.extend_from_slice(&self.{n}.to_le_bytes());"
            );
        }
        "bytes16" | "bytes32" => {
            let _ = writeln!(out, "        out.extend_from_slice(&self.{n});");
        }
        "string" => {
            let _ = writeln!(out, "        let b = self.{n}.as_bytes();");
            let _ = writeln!(
                out,
                "        out.extend_from_slice(&(b.len() as u32).to_le_bytes());"
            );
            let _ = writeln!(out, "        out.extend_from_slice(b);");
        }
        "bytes" => {
            let _ = writeln!(
                out,
                "        out.extend_from_slice(&(self.{n}.len() as u32).to_le_bytes());"
            );
            let _ = writeln!(out, "        out.extend_from_slice(&self.{n});");
        }
        other if is_enum(schema, other) => {
            let _ = writeln!(out, "        out.push(self.{n} as u8);");
        }
        other if is_message(schema, other) => {
            let _ = writeln!(out, "        self.{n}.encode_into(out);");
        }
        other => {
            if other.starts_with("list<") {
                let _ = writeln!(
                    out,
                    "        out.extend_from_slice(&(self.{n}.len() as u32).to_le_bytes());"
                );
                let _ = writeln!(out, "        for item in &self.{n} {{");
                let _ = writeln!(out, "            item.encode_into(out);");
                let _ = writeln!(out, "        }}");
            }
        }
    }
}

fn emit_rust_decode_field(out: &mut String, schema: &Schema, f: &FieldDef) {
    let n = &f.name;
    match f.ty.as_str() {
        "bool" => {
            let _ = writeln!(out, "        let {n} = sub.read_bool()?;");
        }
        "u8" => {
            let _ = writeln!(out, "        let {n} = sub.read_u8()?;");
        }
        "u16" => {
            let _ = writeln!(out, "        let {n} = sub.read_u16()?;");
        }
        "u32" => {
            let _ = writeln!(out, "        let {n} = sub.read_u32()?;");
        }
        "u64" => {
            let _ = writeln!(out, "        let {n} = sub.read_u64()?;");
        }
        "u128" => {
            let _ = writeln!(out, "        let {n} = sub.read_u128()?;");
        }
        "i32" => {
            let _ = writeln!(out, "        let {n} = sub.read_i32()?;");
        }
        "i64" => {
            let _ = writeln!(out, "        let {n} = sub.read_i64()?;");
        }
        "bytes16" => {
            let _ = writeln!(out, "        let {n} = sub.read_array::<16>()?;");
        }
        "bytes32" => {
            let _ = writeln!(out, "        let {n} = sub.read_array::<32>()?;");
        }
        "string" => {
            let _ = writeln!(out, "        let {n} = sub.read_string()?;");
        }
        "bytes" => {
            let _ = writeln!(out, "        let {n} = sub.read_bytes()?;");
        }
        other if is_enum(schema, other) => {
            let _ = writeln!(out, "        let {n} = {other}::from_u8(sub.read_u8()?)?;");
        }
        other if is_message(schema, other) => {
            let _ = writeln!(out, "        let {n} = {other}::decode_from(&mut sub)?;");
        }
        other => {
            if let Some(inner) = other
                .strip_prefix("list<")
                .and_then(|s| s.strip_suffix('>'))
            {
                let _ = writeln!(out, "        let {n}_len = sub.read_u32()? as usize;");
                let _ = writeln!(
                    out,
                    "        let mut {n} = Vec::with_capacity({n}_len.min(4096));"
                );
                let _ = writeln!(out, "        for _ in 0..{n}_len {{");
                let _ = writeln!(
                    out,
                    "            {n}.push({inner}::decode_from(&mut sub)?);"
                );
                let _ = writeln!(out, "        }}");
            }
        }
    }
}

/// Emit zero-dependency pure-Python 3.10+ typed stubs matching `emit_rust`.
pub fn emit_python(schema: &Schema) -> String {
    let mut out = String::new();
    out.push_str("# @generated by rvrpc-codegen — DO NOT EDIT.\n");
    out.push_str("# Zero external dependencies: pure Python 3.10+ stdlib (`struct`, `dataclasses`, `enum`).\n\n");
    out.push_str("from __future__ import annotations\n\n");
    out.push_str("import enum\nimport struct\nfrom dataclasses import dataclass\nfrom typing import List, Optional, Tuple\n\n");
    let _ = writeln!(out, "SCHEMA_PROTOCOL_VERSION = {}", schema.protocol_version);
    let _ = writeln!(
        out,
        "SCHEMA_MIN_PROTOCOL_VERSION = {}\n",
        schema.min_protocol_version
    );

    for en in &schema.enums {
        let _ = writeln!(out, "class {}(enum.IntEnum):", en.name);
        for (vname, vval) in &en.variants {
            let _ = writeln!(out, "    {} = {vval}", to_snake(vname).to_ascii_uppercase());
        }
        out.push('\n');
    }

    for msg in &schema.messages {
        out.push_str("@dataclass\n");
        let _ = writeln!(out, "class {}:", msg.name);
        for f in &msg.fields {
            let _ = writeln!(out, "    {}: {}", f.name, py_type(&f.ty));
        }
        out.push('\n');
        out.push_str("    def encode(self) -> bytes:\n");
        out.push_str("        parts: List[bytes] = []\n");
        for f in &msg.fields {
            emit_py_encode_field(&mut out, schema, f);
        }
        out.push_str("        body = b''.join(parts)\n");
        out.push_str("        return struct.pack('<I', len(body)) + body\n\n");

        out.push_str("    @classmethod\n");
        let _ = writeln!(
            out,
            "    def decode_from(cls, buf: memoryview, offset: int) -> Tuple['{}', int]:",
            msg.name
        );
        out.push_str("        if offset < 0 or offset + 4 > len(buf):\n");
        out.push_str("            raise ValueError('truncated message length prefix')\n");
        out.push_str("        (body_len,) = struct.unpack_from('<I', buf, offset)\n");
        out.push_str("        offset += 4\n");
        out.push_str("        end = offset + body_len\n");
        out.push_str("        if end > len(buf):\n");
        out.push_str("            raise ValueError(f'truncated message body: need {end}, have {len(buf)}')\n");
        out.push_str("        sub = buf[offset:end]\n");
        out.push_str("        sub_len = len(sub)\n");
        out.push_str("        cur = 0\n");
        for f in &msg.fields {
            emit_py_decode_field(&mut out, schema, f);
        }
        out.push_str(
            "        # Forward-compatibility: skip any unknown trailing bytes inside body_len.\n",
        );
        out.push_str("        return cls(\n");
        for f in &msg.fields {
            let _ = writeln!(out, "            {}={},", f.name, f.name);
        }
        out.push_str("        ), end\n\n");

        out.push_str("    @classmethod\n");
        let _ = writeln!(out, "    def decode(cls, data: bytes) -> '{}':", msg.name);
        out.push_str("        obj, _ = cls.decode_from(memoryview(data), 0)\n");
        out.push_str("        return obj\n\n");
    }

    for m in &schema.methods {
        let _ = writeln!(
            out,
            "METHOD_{} = {}",
            to_snake(&m.name).to_ascii_uppercase(),
            m.id
        );
    }
    out.push('\n');

    let _ = writeln!(out, "class {}Client:", schema.service_name);
    out.push_str(
        "    def __init__(self, conn, *, auth_token: Optional[str] = None) -> None:\n        self.conn = conn\n        self.auth_token = auth_token\n\n",
    );
    for m in &schema.methods {
        let fn_name = to_snake(&m.name);
        let const_name = format!("METHOD_{}", fn_name.to_ascii_uppercase());
        if m.kind == "unary" {
            let _ = writeln!(
                out,
                "    def {fn_name}(self, req: {}, *, deadline_ms: int = 5000, auth_token: Optional[str] = None, metadata=None, durable: bool = False, stale_ok: bool = False) -> {}:",
                m.request, m.response
            );
            let _ = writeln!(
                out,
                "        tok = self.auth_token if auth_token is None else auth_token"
            );
            let _ = writeln!(
                out,
                "        raw = self.conn.call_unary({const_name}, req.encode(), deadline_ms=deadline_ms, auth_token=tok, metadata=metadata, durable=durable, stale_ok=stale_ok)"
            );
            let _ = writeln!(out, "        return {}.decode(raw)\n", m.response);
        } else {
            let _ = writeln!(
                out,
                "    def open_{fn_name}(self, *, deadline_ms: int = 5000, auth_token: Optional[str] = None, metadata=None, durable: bool = False, stale_ok: bool = False):"
            );
            let _ = writeln!(
                out,
                "        tok = self.auth_token if auth_token is None else auth_token"
            );
            let _ = writeln!(
                out,
                "        return self.conn.open_stream({const_name}, deadline_ms=deadline_ms, auth_token=tok, metadata=metadata, durable=durable, stale_ok=stale_ok)\n"
            );
        }
    }
    out
}

fn py_type(ty: &str) -> String {
    match ty {
        "bool" => "bool".to_owned(),
        "u8" | "u16" | "u32" | "u64" | "u128" | "i32" | "i64" => "int".to_owned(),
        "bytes16" | "bytes32" | "bytes" => "bytes".to_owned(),
        "string" => "str".to_owned(),
        other => {
            if let Some(inner) = other
                .strip_prefix("list<")
                .and_then(|s| s.strip_suffix('>'))
            {
                format!("List[{}]", py_type(inner))
            } else {
                other.to_owned()
            }
        }
    }
}

fn emit_py_encode_field(out: &mut String, schema: &Schema, f: &FieldDef) {
    let n = &f.name;
    match f.ty.as_str() {
        "bool" => {
            let _ = writeln!(
                out,
                "        parts.append(struct.pack('<B', 1 if self.{n} else 0))"
            );
        }
        "u8" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<B', self.{n}))");
        }
        "u16" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<H', self.{n}))");
        }
        "u32" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<I', self.{n}))");
        }
        "u64" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<Q', self.{n}))");
        }
        "u128" => {
            let _ = writeln!(
                out,
                "        parts.append(int(self.{n}).to_bytes(16, 'little', signed=False))"
            );
        }
        "i32" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<i', self.{n}))");
        }
        "i64" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<q', self.{n}))");
        }
        "bytes16" => {
            let _ = writeln!(
                out,
                "        if len(self.{n}) != 16: raise ValueError('{n} must be 16 bytes')\n        parts.append(self.{n})"
            );
        }
        "bytes32" => {
            let _ = writeln!(
                out,
                "        if len(self.{n}) != 32: raise ValueError('{n} must be 32 bytes')\n        parts.append(self.{n})"
            );
        }
        "string" => {
            let _ = writeln!(out, "        _b = self.{n}.encode('utf-8')");
            let _ = writeln!(out, "        parts.append(struct.pack('<I', len(_b)) + _b)");
        }
        "bytes" => {
            let _ = writeln!(
                out,
                "        parts.append(struct.pack('<I', len(self.{n})) + self.{n})"
            );
        }
        other if is_enum(schema, other) => {
            let _ = writeln!(
                out,
                "        parts.append(struct.pack('<B', int(self.{n})))"
            );
        }
        other if is_message(schema, other) => {
            let _ = writeln!(out, "        parts.append(self.{n}.encode())");
        }
        other => {
            if other.starts_with("list<") {
                let _ = writeln!(
                    out,
                    "        parts.append(struct.pack('<I', len(self.{n})))"
                );
                let _ = writeln!(
                    out,
                    "        for _item in self.{n}: parts.append(_item.encode())"
                );
            }
        }
    }
}

fn emit_py_decode_field(out: &mut String, schema: &Schema, f: &FieldDef) {
    let n = &f.name;
    match f.ty.as_str() {
        "bool" => {
            let _ = writeln!(
                out,
                "        if cur + 1 > sub_len: raise ValueError('truncated bool field {n}')"
            );
            let _ = writeln!(out, "        _{n}_b = sub[cur]; cur += 1");
            let _ = writeln!(
                out,
                "        if _{n}_b not in (0, 1): raise ValueError(f'invalid bool byte {{_{n}_b}} for {n}')"
            );
            let _ = writeln!(out, "        {n} = _{n}_b == 1");
        }
        "u8" => {
            let _ = writeln!(
                out,
                "        if cur + 1 > sub_len: raise ValueError('truncated u8 field {n}')"
            );
            let _ = writeln!(out, "        {n} = sub[cur]; cur += 1");
        }
        "u16" => {
            let _ = writeln!(
                out,
                "        if cur + 2 > sub_len: raise ValueError('truncated u16 field {n}')"
            );
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<H', sub, cur); cur += 2"
            );
        }
        "u32" => {
            let _ = writeln!(
                out,
                "        if cur + 4 > sub_len: raise ValueError('truncated u32 field {n}')"
            );
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<I', sub, cur); cur += 4"
            );
        }
        "u64" => {
            let _ = writeln!(
                out,
                "        if cur + 8 > sub_len: raise ValueError('truncated u64 field {n}')"
            );
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<Q', sub, cur); cur += 8"
            );
        }
        "u128" => {
            let _ = writeln!(
                out,
                "        if cur + 16 > sub_len: raise ValueError('truncated u128 field {n}')"
            );
            let _ = writeln!(
                out,
                "        {n} = int.from_bytes(sub[cur:cur + 16], 'little', signed=False); cur += 16"
            );
        }
        "i32" => {
            let _ = writeln!(
                out,
                "        if cur + 4 > sub_len: raise ValueError('truncated i32 field {n}')"
            );
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<i', sub, cur); cur += 4"
            );
        }
        "i64" => {
            let _ = writeln!(
                out,
                "        if cur + 8 > sub_len: raise ValueError('truncated i64 field {n}')"
            );
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<q', sub, cur); cur += 8"
            );
        }
        "bytes16" => {
            let _ = writeln!(
                out,
                "        if cur + 16 > sub_len: raise ValueError('truncated bytes16 field {n}')"
            );
            let _ = writeln!(out, "        {n} = bytes(sub[cur:cur + 16]); cur += 16");
        }
        "bytes32" => {
            let _ = writeln!(
                out,
                "        if cur + 32 > sub_len: raise ValueError('truncated bytes32 field {n}')"
            );
            let _ = writeln!(out, "        {n} = bytes(sub[cur:cur + 32]); cur += 32");
        }
        "string" => {
            let _ = writeln!(
                out,
                "        if cur + 4 > sub_len: raise ValueError('truncated string len for {n}')"
            );
            let _ = writeln!(
                out,
                "        (_slen,) = struct.unpack_from('<I', sub, cur); cur += 4"
            );
            let _ = writeln!(
                out,
                "        if cur + _slen > sub_len: raise ValueError('truncated string body for {n}')"
            );
            let _ = writeln!(
                out,
                "        {n} = bytes(sub[cur:cur + _slen]).decode('utf-8'); cur += _slen"
            );
        }
        "bytes" => {
            let _ = writeln!(
                out,
                "        if cur + 4 > sub_len: raise ValueError('truncated bytes len for {n}')"
            );
            let _ = writeln!(
                out,
                "        (_blen,) = struct.unpack_from('<I', sub, cur); cur += 4"
            );
            let _ = writeln!(
                out,
                "        if cur + _blen > sub_len: raise ValueError('truncated bytes body for {n}')"
            );
            let _ = writeln!(
                out,
                "        {n} = bytes(sub[cur:cur + _blen]); cur += _blen"
            );
        }
        other if is_enum(schema, other) => {
            let _ = writeln!(
                out,
                "        if cur + 1 > sub_len: raise ValueError('truncated enum field {n}')"
            );
            let _ = writeln!(out, "        {n} = {other}(sub[cur]); cur += 1");
        }
        other if is_message(schema, other) => {
            let _ = writeln!(out, "        {n}, cur = {other}.decode_from(sub, cur)");
        }
        other => {
            if let Some(inner) = other
                .strip_prefix("list<")
                .and_then(|s| s.strip_suffix('>'))
            {
                let _ = writeln!(
                    out,
                    "        if cur + 4 > sub_len: raise ValueError('truncated list len for {n}')"
                );
                let _ = writeln!(
                    out,
                    "        (_{n}_len,) = struct.unpack_from('<I', sub, cur); cur += 4"
                );
                let _ = writeln!(
                    out,
                    "        if _{n}_len * 4 > sub_len - cur: raise ValueError('list len exceeds remaining bytes for {n}')"
                );
                let _ = writeln!(out, "        {n}: List[{inner}] = []");
                let _ = writeln!(out, "        for _ in range(_{n}_len):");
                let _ = writeln!(
                    out,
                    "            _elem, cur = {inner}.decode_from(sub, cur)"
                );
                let _ = writeln!(out, "            {n}.append(_elem)");
            }
        }
    }
}
