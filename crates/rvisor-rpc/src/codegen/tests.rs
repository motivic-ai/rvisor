//! Unit tests for `rvisor_rpc::codegen` (HTTP schema parsing, validation, and deterministic emission).

use super::{
    emit_openapi, emit_python_http, emit_rust_http, emit_typescript, parse_http_schema,
    parse_schema,
};

const EDGE_SCHEMA: &str = include_str!("../../schema/rvisor_edge.toml");
const HTTP_SCHEMA: &str = include_str!("../../schema/rvisor_http.toml");

#[test]
fn parses_production_http_schema_and_enforces_2906_invariants() {
    let schema = parse_http_schema(HTTP_SCHEMA).expect("parse rvisor_http.toml");
    assert_eq!(schema.api_name, "rvisor");
    assert_eq!(schema.base_path, "/v1");
    assert!(schema.enums.len() >= 21);
    assert!(schema.models.len() >= 60);
    assert_eq!(schema.endpoints.len(), 73);

    // #2906 Part 2 invariants: zero compat shims, no /v1/frontend/*, no queue_object_id/next_revision.
    for ep in &schema.endpoints {
        assert!(
            !ep.path.starts_with("/v1/frontend"),
            "unexpected frontend route: {}",
            ep.path
        );
    }
    for model in &schema.models {
        for field in &model.fields {
            assert_ne!(field.name, "wait_ready");
            assert_ne!(field.name, "queue_object_id");
            assert_ne!(field.name, "next_revision");
        }
    }
}

#[test]
fn rejects_invalid_http_schemas() {
    let dup_enum = r#"
[api]
name = "t"
[[enum]]
name = "A"
values = ["x"]
[[enum]]
name = "A"
values = ["y"]
"#;
    assert!(parse_http_schema(dup_enum).is_err());

    let bad_method = r#"
[api]
name = "t"
[[model]]
name = "Res"
fields = [{ name = "ok", ty = "bool", required = true }]
[[endpoint]]
name = "bad"
method = "TRACE"
path = "/v1/bad"
response = "Res"
"#;
    assert!(parse_http_schema(bad_method).is_err());

    let bad_path_params = r#"
[api]
name = "t"
[[model]]
name = "Res"
fields = [{ name = "ok", ty = "bool", required = true }]
[[endpoint]]
name = "get_item"
method = "GET"
path = "/v1/items/{id}"
response = "Res"
"#;
    assert!(parse_http_schema(bad_path_params).is_err());

    let unknown_type = r#"
[api]
name = "t"
[[model]]
name = "Bad"
fields = [{ name = "x", ty = "DoesNotExist", required = true }]
"#;
    assert!(parse_http_schema(unknown_type).is_err());
}

#[test]
fn emitters_are_deterministic_and_include_key_symbols() {
    let http = parse_http_schema(HTTP_SCHEMA).expect("parse http schema");
    let rvrp = parse_schema(EDGE_SCHEMA).expect("parse rvrp schema");

    let rs1 = emit_rust_http(&http);
    let rs2 = emit_rust_http(&http);
    assert_eq!(rs1, rs2);
    assert!(rs1.contains("#![forbid(unsafe_code)]"));
    assert!(rs1.contains("pub struct CreateSandboxRequest"));
    assert!(rs1.contains("pub fn put_tunnel_path("));

    let py1 = emit_python_http(&http);
    let py2 = emit_python_http(&http);
    assert_eq!(py1, py2);
    assert!(py1.contains("class GeneratedHttpClient:"));
    assert!(py1.contains("def rotate_tunnel("));

    let ts1 = emit_typescript(&http, Some(&rvrp));
    let ts2 = emit_typescript(&http, Some(&rvrp));
    assert_eq!(ts1, ts2);
    assert!(ts1.contains("export class GeneratedApiClient"));
    assert!(ts1.contains("export const RVRP_METHODS = {"));
    assert!(!ts1.contains("\nenum "));

    let oa1 = emit_openapi(&http);
    let oa2 = emit_openapi(&http);
    assert_eq!(oa1, oa2);
    assert!(oa1.contains("\"openapi\": \"3.1.0\""));
    assert!(oa1.contains("\"/v1/sandboxes/{id}/tunnels/{port}/rotate\""));
}
