#![forbid(unsafe_code)]

//! Single-source schema code generator for `rvisor-rpc` (Candidate 2).
//!
//! Reads `schema/rvisor_edge.toml` (zero external dependencies) and emits:
//! 1. Rust wire types + typed client + service trait (`--rust-out <path>`)
//! 2. Zero-dependency pure-Python 3.10+ typed stubs (`--python-out <path>`)
//!
//! Wire format invariant (forward/backward compatibility):
//! Every encoded message starts with a `u32` LE `body_len` followed by the fixed-order
//! fields. Older decoders read the fields they understand and advance cleanly past any
//! unknown trailing bytes (`body_len`), matching Issue #98's versioning rule.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process;

#[derive(Debug)]
struct Schema {
    service_name: String,
    protocol_version: u16,
    min_protocol_version: u16,
    enums: Vec<EnumDef>,
    messages: Vec<MessageDef>,
    methods: Vec<MethodDef>,
}

#[derive(Debug)]
struct EnumDef {
    name: String,
    variants: Vec<(String, u8)>,
}

#[derive(Debug)]
struct FieldDef {
    name: String,
    ty: String,
}

#[derive(Debug)]
struct MessageDef {
    name: String,
    fields: Vec<FieldDef>,
}

#[derive(Debug)]
struct MethodDef {
    id: u16,
    name: String,
    request: String,
    response: String,
    kind: String,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut schema_path: Option<PathBuf> = None;
    let mut rust_out: Option<PathBuf> = None;
    let mut python_out: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--schema" => {
                i += 1;
                schema_path = args.get(i).map(PathBuf::from);
            }
            "--rust-out" => {
                i += 1;
                rust_out = args.get(i).map(PathBuf::from);
            }
            "--python-out" => {
                i += 1;
                python_out = args.get(i).map(PathBuf::from);
            }
            other => {
                eprintln!("unknown argument: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }

    let schema_path = schema_path.unwrap_or_else(|| PathBuf::from("schema/rvisor_edge.toml"));
    let raw = fs::read_to_string(&schema_path).unwrap_or_else(|e| {
        eprintln!("failed to read `{}`: {e}", schema_path.display());
        process::exit(1);
    });
    let schema = parse_schema(&raw).unwrap_or_else(|e| {
        eprintln!("schema parse error: {e}");
        process::exit(1);
    });

    if let Some(out) = rust_out {
        if let Some(p) = out.parent()
            && !p.as_os_str().is_empty()
        {
            fs::create_dir_all(p).expect("create rust-out parent dir");
        }
        let code = emit_rust(&schema);
        fs::write(&out, code).expect("write generated rust");
        eprintln!("generated Rust stubs: {}", out.display());
    }
    if let Some(out) = python_out {
        if let Some(p) = out.parent()
            && !p.as_os_str().is_empty()
        {
            fs::create_dir_all(p).expect("create python-out parent dir");
        }
        let code = emit_python(&schema);
        fs::write(&out, code).expect("write generated python");
        eprintln!("generated Python stubs: {}", out.display());
    }
}

fn parse_schema(raw: &str) -> Result<Schema, String> {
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
        let line = raw_line.split('#').next().unwrap_or("").trim();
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
                    let (n, ty) = parse_inline_field(line)?;
                    m.fields.push(FieldDef { name: n, ty });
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

fn rust_type(ty: &str) -> String {
    match ty {
        "bool" => "bool".to_owned(),
        "u8" => "u8".to_owned(),
        "u16" => "u16".to_owned(),
        "u32" => "u32".to_owned(),
        "u64" => "u64".to_owned(),
        "i32" => "i32".to_owned(),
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

fn emit_rust(schema: &Schema) -> String {
    let mut out = String::new();
    out.push_str("// @generated by rvrpc-codegen from schema/rvisor_edge.toml — DO NOT EDIT.\n");
    out.push_str("#![allow(dead_code, clippy::all)]\n\n");
    out.push_str(
        "use crate::wire::{CallOptions, ClientConn, ClientStream, RpcError, WireCursor};\n\n",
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
            "            other => Err(RpcError::protocol(format!(\"invalid {} discriminant {{other}}\"))),\n        }}\n    }}\n}}\n",
            en.name
        );
    }

    for msg in &schema.messages {
        let _ = writeln!(out, "#[derive(Clone, Debug, Eq, PartialEq)]");
        let _ = writeln!(out, "pub struct {} {{", msg.name);
        for f in &msg.fields {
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
        out.push_str("        // Forward-compatibility: unknown trailing bytes inside body_len are ignored.\n");
        out.push_str("        Ok(Self {\n");
        for f in &msg.fields {
            let _ = writeln!(out, "            {},", f.name);
        }
        out.push_str("        })\n    }\n\n");

        out.push_str("    pub fn decode(bytes: &[u8]) -> Result<Self, RpcError> {\n");
        out.push_str("        let mut cur = WireCursor::new(bytes);\n");
        out.push_str("        Self::decode_from(&mut cur)\n    }\n");
        out.push_str("}\n\n");
    }

    // Method ID constants
    for m in &schema.methods {
        let _ = writeln!(
            out,
            "pub const METHOD_{}: u16 = {};",
            to_snake(&m.name).to_ascii_uppercase(),
            m.id
        );
    }
    out.push('\n');

    // Typed client wrapper
    let _ = writeln!(out, "pub struct {}Client {{", schema.service_name);
    out.push_str("    conn: ClientConn,\n}\n\n");
    let _ = writeln!(out, "impl {}Client {{", schema.service_name);
    out.push_str("    pub fn new(conn: ClientConn) -> Self { Self { conn } }\n");
    out.push_str("    pub fn conn(&self) -> &ClientConn { &self.conn }\n");
    for m in &schema.methods {
        let fn_name = to_snake(&m.name);
        let const_name = format!("METHOD_{}", fn_name.to_ascii_uppercase());
        if m.kind == "unary" {
            let _ = writeln!(
                out,
                "    pub fn {fn_name}(&self, req: &{}, opts: &CallOptions) -> Result<{}, RpcError> {{",
                m.request, m.response
            );
            let _ = writeln!(
                out,
                "        let raw = self.conn.call_unary({const_name}, &req.encode(), opts)?;"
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
        "u16" => {
            let _ = writeln!(
                out,
                "        out.extend_from_slice(&self.{n}.to_le_bytes());"
            );
        }
        "u32" => {
            let _ = writeln!(
                out,
                "        out.extend_from_slice(&self.{n}.to_le_bytes());"
            );
        }
        "u64" => {
            let _ = writeln!(
                out,
                "        out.extend_from_slice(&self.{n}.to_le_bytes());"
            );
        }
        "i32" => {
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
            let _ = writeln!(out, "        let {n} = sub.read_u8()? != 0;");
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
        "i32" => {
            let _ = writeln!(out, "        let {n} = sub.read_i32()?;");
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

fn emit_python(schema: &Schema) -> String {
    let mut out = String::new();
    out.push_str("# @generated by rvrpc-codegen from schema/rvisor_edge.toml — DO NOT EDIT.\n");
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
        out.push_str("        (body_len,) = struct.unpack_from('<I', buf, offset)\n");
        out.push_str("        offset += 4\n");
        out.push_str("        end = offset + body_len\n");
        out.push_str("        cur = offset\n");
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
                "    def {fn_name}(self, req: {}, *, deadline_ms: int = 5000, auth_token: Optional[str] = None, metadata=None) -> {}:",
                m.request, m.response
            );
            let _ = writeln!(
                out,
                "        tok = self.auth_token if auth_token is None else auth_token"
            );
            let _ = writeln!(
                out,
                "        raw = self.conn.call_unary({const_name}, req.encode(), deadline_ms=deadline_ms, auth_token=tok, metadata=metadata)"
            );
            let _ = writeln!(out, "        return {}.decode(raw)\n", m.response);
        } else {
            let _ = writeln!(
                out,
                "    def open_{fn_name}(self, *, deadline_ms: int = 5000, auth_token: Optional[str] = None, metadata=None):"
            );
            let _ = writeln!(
                out,
                "        tok = self.auth_token if auth_token is None else auth_token"
            );
            let _ = writeln!(
                out,
                "        return self.conn.open_stream({const_name}, deadline_ms=deadline_ms, auth_token=tok, metadata=metadata)\n"
            );
        }
    }
    out
}

fn py_type(ty: &str) -> String {
    match ty {
        "bool" => "bool".to_owned(),
        "u8" | "u16" | "u32" | "u64" | "i32" => "int".to_owned(),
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
        "i32" => {
            let _ = writeln!(out, "        parts.append(struct.pack('<i', self.{n}))");
        }
        "bytes16" => {
            let _ = writeln!(
                out,
                "        assert len(self.{n}) == 16; parts.append(self.{n})"
            );
        }
        "bytes32" => {
            let _ = writeln!(
                out,
                "        assert len(self.{n}) == 32; parts.append(self.{n})"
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
            let _ = writeln!(out, "        {n} = buf[cur] != 0; cur += 1");
        }
        "u8" => {
            let _ = writeln!(out, "        {n} = buf[cur]; cur += 1");
        }
        "u16" => {
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<H', buf, cur); cur += 2"
            );
        }
        "u32" => {
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<I', buf, cur); cur += 4"
            );
        }
        "u64" => {
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<Q', buf, cur); cur += 8"
            );
        }
        "i32" => {
            let _ = writeln!(
                out,
                "        ({n},) = struct.unpack_from('<i', buf, cur); cur += 4"
            );
        }
        "bytes16" => {
            let _ = writeln!(out, "        {n} = bytes(buf[cur:cur + 16]); cur += 16");
        }
        "bytes32" => {
            let _ = writeln!(out, "        {n} = bytes(buf[cur:cur + 32]); cur += 32");
        }
        "string" => {
            let _ = writeln!(
                out,
                "        (_slen,) = struct.unpack_from('<I', buf, cur); cur += 4"
            );
            let _ = writeln!(
                out,
                "        {n} = bytes(buf[cur:cur + _slen]).decode('utf-8'); cur += _slen"
            );
        }
        "bytes" => {
            let _ = writeln!(
                out,
                "        (_blen,) = struct.unpack_from('<I', buf, cur); cur += 4"
            );
            let _ = writeln!(
                out,
                "        {n} = bytes(buf[cur:cur + _blen]); cur += _blen"
            );
        }
        other if is_enum(schema, other) => {
            let _ = writeln!(out, "        {n} = {other}(buf[cur]); cur += 1");
        }
        other => {
            if let Some(inner) = other
                .strip_prefix("list<")
                .and_then(|s| s.strip_suffix('>'))
            {
                let _ = writeln!(
                    out,
                    "        (_{n}_len,) = struct.unpack_from('<I', buf, cur); cur += 4"
                );
                let _ = writeln!(out, "        {n}: List[{inner}] = []");
                let _ = writeln!(out, "        for _ in range(_{n}_len):");
                let _ = writeln!(
                    out,
                    "            _elem, cur = {inner}.decode_from(buf, cur)"
                );
                let _ = writeln!(out, "            {n}.append(_elem)");
            }
        }
    }
}
