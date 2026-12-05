//! Single-source schema code generators for `rvisor-rpc` (`RVRP` binary RPC)
//! and the public HTTP `/v1/*` API (`rvisor_http.toml`).
//!
//! Zero external dependencies; `#![forbid(unsafe_code)]`.

pub mod http_schema;
pub mod openapi;
pub mod python_http;
pub mod rust_http;
pub mod rvrp;
pub mod typescript;

#[cfg(test)]
mod tests;

pub use http_schema::{
    BodyFormat, HttpEndpointDef, HttpEnumDef, HttpFieldDef, HttpModelDef, HttpParamDef, HttpSchema,
    parse_http_schema,
};
pub use openapi::emit_openapi;
pub use python_http::emit_python_http;
pub use rust_http::emit_rust_http;
pub use rvrp::{
    EnumDef, FieldDef, MessageDef, MethodDef, Schema, emit_python, emit_rust,
    emit_rust_with_wire_path, parse_schema,
};
pub use typescript::emit_typescript;
