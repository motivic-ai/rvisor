//! Unit tests for `rvisor_rpc::codegen` (HTTP schema parsing, validation, and deterministic emission).

use super::{
    BodyFormat, emit_openapi, emit_python_http, emit_rust_http, emit_typescript, parse_http_schema,
    parse_schema,
};

const EDGE_SCHEMA: &str = include_str!("../../schema/rvisor_edge.toml");
const HTTP_SCHEMA: &str = include_str!("../../schema/rvisor_http.toml");

#[test]
fn parses_production_http_schema_and_enforces_2906_invariants() {
    let schema = parse_http_schema(HTTP_SCHEMA).expect("parse rvisor_http.toml");
    assert_eq!(schema.api_name, "rvisor");
    assert_eq!(schema.base_path, "/v1");
    assert!(schema.enums.len() >= 30);
    assert!(schema.models.len() >= 120);
    assert_eq!(schema.endpoints.len(), 106);

    // #2906 Part 2 & #3182 invariants: zero compat shims, no /v1/frontend/*,
    // no /v1/server-templates*, no /v1/sandboxes/{...} job-action paths,
    // no queue_object_id/next_revision/sandbox_id/tenant_id, JobRuntime == ["warden", "vivid", "bare"].
    for ep in &schema.endpoints {
        assert!(
            !ep.path.starts_with("/v1/frontend"),
            "unexpected frontend route: {}",
            ep.path
        );
        assert!(
            !ep.path.starts_with("/v1/server-templates"),
            "unexpected server-templates route: {}",
            ep.path
        );
        assert!(
            !ep.path.starts_with("/v1/sandboxes/{"),
            "unexpected /v1/sandboxes/{{...}} job-action route: {}",
            ep.path
        );
    }
    for model in &schema.models {
        for field in &model.fields {
            assert_ne!(field.name, "wait_ready");
            assert_ne!(field.name, "queue_object_id");
            assert_ne!(field.name, "next_revision");
            assert_ne!(
                field.name, "sandbox_id",
                "unexpected sandbox_id field on model {}",
                model.name
            );
            assert_ne!(
                field.name, "tenant_id",
                "unexpected tenant_id field on model {}",
                model.name
            );
        }
    }
    let job_runtime = schema
        .enums
        .iter()
        .find(|e| e.name == "JobRuntime")
        .expect("JobRuntime enum");
    assert_eq!(job_runtime.values, vec!["warden", "vivid", "bare"]);

    // Verify explicit body formats on streaming / binary routes.
    let fs_read = schema
        .endpoints
        .iter()
        .find(|e| e.name == "fs_read_file")
        .expect("fs_read_file endpoint");
    assert_eq!(fs_read.request_format, BodyFormat::Json);
    assert_eq!(fs_read.response_format, BodyFormat::Bytes);
    assert!(fs_read.response.is_none());

    let fs_write = schema
        .endpoints
        .iter()
        .find(|e| e.name == "fs_write_file")
        .expect("fs_write_file endpoint");
    assert_eq!(fs_write.request_format, BodyFormat::Bytes);
    assert!(fs_write.request.is_none());
    assert_eq!(fs_write.response_format, BodyFormat::Json);

    let fs_watch = schema
        .endpoints
        .iter()
        .find(|e| e.name == "fs_watch")
        .expect("fs_watch endpoint");
    assert_eq!(fs_watch.response_format, BodyFormat::Ndjson);
    assert_eq!(fs_watch.response.as_deref(), Some("FsWatchEvent"));

    let exec_stream = schema
        .endpoints
        .iter()
        .find(|e| e.name == "exec_stream")
        .expect("exec_stream endpoint");
    assert_eq!(exec_stream.response_format, BodyFormat::Ndjson);
    assert_eq!(exec_stream.response.as_deref(), Some("ExecStreamEvent"));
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

    let bytes_req_with_model = r#"
[api]
name = "t"
[[model]]
name = "Res"
fields = [{ name = "ok", ty = "bool", required = true }]
[[endpoint]]
name = "upload"
method = "PUT"
path = "/v1/upload"
request = "Res"
request_format = "bytes"
response = "Res"
"#;
    assert!(parse_http_schema(bytes_req_with_model).is_err());

    let bytes_res_with_model = r#"
[api]
name = "t"
[[model]]
name = "Res"
fields = [{ name = "ok", ty = "bool", required = true }]
[[endpoint]]
name = "download"
method = "GET"
path = "/v1/download"
response = "Res"
response_format = "bytes"
"#;
    assert!(parse_http_schema(bytes_res_with_model).is_err());

    let ndjson_without_model = r#"
[api]
name = "t"
[[endpoint]]
name = "watch"
method = "GET"
path = "/v1/watch"
response_format = "ndjson"
"#;
    assert!(parse_http_schema(ndjson_without_model).is_err());

    let ndjson_request = r#"
[api]
name = "t"
[[model]]
name = "Res"
fields = [{ name = "ok", ty = "bool", required = true }]
[[endpoint]]
name = "stream_in"
method = "POST"
path = "/v1/in"
request_format = "ndjson"
response = "Res"
"#;
    assert!(parse_http_schema(ndjson_request).is_err());

    let colliding_path_params = r#"
[api]
name = "t"
[[model]]
name = "Res"
fields = [{ name = "ok", ty = "bool", required = true }]
[[endpoint]]
name = "get_one"
method = "GET"
path = "/v1/items/{id}"
path_params = [{ name = "id", ty = "string" }]
response = "Res"
[[endpoint]]
name = "del_one"
method = "DELETE"
path = "/v1/items/{name}"
path_params = [{ name = "name", ty = "string" }]
response = "Res"
"#;
    assert!(parse_http_schema(colliding_path_params).is_err());
}

#[test]
fn emitters_are_deterministic_and_include_key_symbols() {
    let http = parse_http_schema(HTTP_SCHEMA).expect("parse http schema");
    let rvrp = parse_schema(EDGE_SCHEMA).expect("parse rvrp schema");

    let rs1 = emit_rust_http(&http);
    let rs2 = emit_rust_http(&http);
    assert_eq!(rs1, rs2);
    assert!(rs1.contains("#![forbid(unsafe_code)]"));
    assert!(rs1.contains("pub enum WireDecodeError"));
    assert!(rs1.contains("pub const MAX_WIRE_JSON_BYTES: usize = 16 * 1024 * 1024;"));
    assert!(rs1.contains("pub struct CreateSandboxRequest"));
    assert!(rs1.contains("pub fn from_json_str(s: &str) -> Result<Self, WireDecodeError>"));
    assert!(rs1.contains("pub fn from_json_slice(bytes: &[u8]) -> Result<Self, WireDecodeError>"));
    assert!(rs1.contains("pub fn put_tunnel_path("));
    assert!(rs1.contains("pub fn put_named_image_path("));
    assert!(rs1.contains("pub fn put_function_variant_path("));
    assert!(rs1.contains("pub fn set_function_init_snapshot_path("));
    assert!(rs1.contains("pub fn list_jobs_path("));
    assert!(rs1.contains("pub fn rollback_job_path("));
    assert!(rs1.contains("pub fn export_job_image_path("));
    assert!(rs1.contains("pub fn diff_job_path("));
    assert!(rs1.contains("pub fn exec_get_path("));
    assert!(rs1.contains("pub fn exec_stdin_path("));
    assert!(rs1.contains("pub fn issue_data_grant_path("));
    assert!(rs1.contains("pub fn create_mesh_path("));
    assert!(rs1.contains("pub fn get_usage_path("));
    assert!(rs1.contains("pub fn get_history_job_path("));
    assert!(rs1.contains("pub fn list_data_objects_path("));
    assert!(rs1.contains("pub fn scan_data_dict_path("));
    assert!(rs1.contains("pub fn peek_data_queue_path("));
    assert!(rs1.contains("pub fn get_job_metrics_path("));
    assert!(rs1.contains("response_format: BodyFormat::Bytes"));
    assert!(rs1.contains("response_format: BodyFormat::Ndjson"));

    let py1 = emit_python_http(&http);
    let py2 = emit_python_http(&http);
    assert_eq!(py1, py2);
    assert!(py1.contains("class GeneratedHttpClient:"));
    assert!(py1.contains("def rotate_tunnel("));
    assert!(py1.contains("def _request_bytes("));
    assert!(py1.contains("def _send_bytes("));
    assert!(py1.contains("def _request_ndjson("));
    assert!(py1.contains("def fs_read_file("));
    assert!(py1.contains("def exec_stream("));

    let ts1 = emit_typescript(&http, Some(&rvrp));
    let ts2 = emit_typescript(&http, Some(&rvrp));
    assert_eq!(ts1, ts2);
    assert!(ts1.contains("export class GeneratedApiClient"));
    assert!(ts1.contains("export const RVRP_METHODS = {"));
    assert!(ts1.contains("requestBytes("));
    assert!(ts1.contains("sendBytes<T>("));
    assert!(ts1.contains("streamNdjson<T>("));
    assert!(ts1.contains("async fsReadFile("));
    assert!(ts1.contains("execStream("));
    assert!(!ts1.contains("\nenum "));

    let oa1 = emit_openapi(&http);
    let oa2 = emit_openapi(&http);
    assert_eq!(oa1, oa2);
    assert!(oa1.contains("\"openapi\": \"3.1.0\""));
    assert!(oa1.contains("\"/v1/jobs/{job_id}/tunnels/{port}/rotate\""));
    assert!(oa1.contains("\"/v1/jobs/{job_id}/rollback\""));
    assert!(oa1.contains("\"/v1/jobs/{job_id}/image\""));
    assert!(oa1.contains("\"/v1/jobs/{job_id}/diff\""));
    assert!(oa1.contains("\"/v1/images/{name}\""));
    assert!(oa1.contains("\"/v1/functions/{name}/variants/{variant}\""));
    assert!(oa1.contains("\"/v1/functions/{name}/init-snapshot\""));
    assert!(oa1.contains("\"application/octet-stream\""));
    assert!(oa1.contains("\"application/x-ndjson\""));
}
