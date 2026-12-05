//! Deterministic OpenAPI 3.1.0 JSON emitter from `schema/rvisor_http.toml`.

use std::fmt::Write as _;

use super::http_schema::{BodyFormat, HttpEndpointDef, HttpSchema};

/// Emit a deterministic, 2-space indented OpenAPI 3.1.0 JSON document.
pub fn emit_openapi(schema: &HttpSchema) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"openapi\": \"3.1.0\",\n");
    out.push_str("  \"info\": {\n");
    let _ = writeln!(out, "    \"title\": {},", json_str(&schema.api_title));
    let _ = writeln!(out, "    \"version\": {}", json_str(&schema.api_version));
    out.push_str("  },\n");

    // Group endpoints by path in schema declaration order.
    let mut unique_paths: Vec<&str> = Vec::new();
    for ep in &schema.endpoints {
        if !unique_paths.contains(&ep.path.as_str()) {
            unique_paths.push(ep.path.as_str());
        }
    }

    out.push_str("  \"paths\": {\n");
    for (p_idx, path) in unique_paths.iter().enumerate() {
        let _ = writeln!(out, "    {}: {{", json_str(path));
        let ops: Vec<&HttpEndpointDef> = schema
            .endpoints
            .iter()
            .filter(|e| e.path == *path)
            .collect();
        for (o_idx, ep) in ops.iter().enumerate() {
            let method_lc = ep.method.to_ascii_lowercase();
            let _ = writeln!(out, "      {}: {{", json_str(&method_lc));
            let _ = writeln!(out, "        \"operationId\": {},", json_str(&ep.name));
            let _ = writeln!(out, "        \"summary\": {},", json_str(&ep.summary));
            let _ = writeln!(out, "        \"tags\": [{}],", json_str(&ep.tag));

            let has_params =
                !ep.path_params.is_empty() || !ep.query_params.is_empty() || ep.idempotent;
            if has_params {
                out.push_str("        \"parameters\": [\n");
                let mut params_written = 0usize;
                for p in &ep.path_params {
                    if params_written > 0 {
                        out.push_str(",\n");
                    }
                    params_written += 1;
                    out.push_str("          {\n");
                    let _ = writeln!(out, "            \"name\": {},", json_str(&p.name));
                    out.push_str("            \"in\": \"path\",\n");
                    out.push_str("            \"required\": true,\n");
                    let _ = writeln!(
                        out,
                        "            \"schema\": {}",
                        openapi_type_inline(schema, &p.ty)
                    );
                    out.push_str("          }");
                }
                for q in &ep.query_params {
                    if params_written > 0 {
                        out.push_str(",\n");
                    }
                    params_written += 1;
                    out.push_str("          {\n");
                    let _ = writeln!(out, "            \"name\": {},", json_str(&q.name));
                    out.push_str("            \"in\": \"query\",\n");
                    out.push_str("            \"required\": false,\n");
                    let _ = writeln!(
                        out,
                        "            \"schema\": {}",
                        openapi_type_inline(schema, &q.ty)
                    );
                    out.push_str("          }");
                }
                if ep.idempotent {
                    if params_written > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str("          {\n");
                    out.push_str("            \"name\": \"Idempotency-Key\",\n");
                    out.push_str("            \"in\": \"header\",\n");
                    out.push_str("            \"required\": false,\n");
                    out.push_str("            \"schema\": { \"type\": \"string\" }\n");
                    out.push_str("          }");
                }
                out.push_str("\n        ],\n");
            }

            match ep.request_format {
                BodyFormat::Bytes => {
                    out.push_str("        \"requestBody\": {\n");
                    out.push_str("          \"required\": true,\n");
                    out.push_str("          \"content\": {\n");
                    out.push_str("            \"application/octet-stream\": {\n");
                    out.push_str(
                        "              \"schema\": { \"type\": \"string\", \"format\": \"binary\" }\n",
                    );
                    out.push_str("            }\n");
                    out.push_str("          }\n");
                    out.push_str("        },\n");
                }
                BodyFormat::Json => {
                    if let Some(req) = &ep.request {
                        out.push_str("        \"requestBody\": {\n");
                        out.push_str("          \"required\": false,\n");
                        out.push_str("          \"content\": {\n");
                        out.push_str("            \"application/json\": {\n");
                        let _ = writeln!(
                            out,
                            "              \"schema\": {{ \"$ref\": \"#/components/schemas/{req}\" }}"
                        );
                        out.push_str("            }\n");
                        out.push_str("          }\n");
                        out.push_str("        },\n");
                    }
                }
                BodyFormat::Ndjson => {}
            }

            out.push_str("        \"responses\": {\n");
            out.push_str("          \"200\": {\n");
            out.push_str("            \"description\": \"Success\",\n");
            out.push_str("            \"content\": {\n");
            match ep.response_format {
                BodyFormat::Bytes => {
                    out.push_str("              \"application/octet-stream\": {\n");
                    out.push_str(
                        "                \"schema\": { \"type\": \"string\", \"format\": \"binary\" }\n",
                    );
                    out.push_str("              }\n");
                }
                BodyFormat::Ndjson => {
                    let res = ep.response.as_deref().unwrap_or("ApiErrorEnvelope");
                    out.push_str("              \"application/x-ndjson\": {\n");
                    let _ = writeln!(
                        out,
                        "                \"schema\": {{ \"$ref\": \"#/components/schemas/{res}\" }}"
                    );
                    out.push_str("              }\n");
                }
                BodyFormat::Json => {
                    let res = ep.response.as_deref().unwrap_or("ApiErrorEnvelope");
                    out.push_str("              \"application/json\": {\n");
                    let _ = writeln!(
                        out,
                        "                \"schema\": {{ \"$ref\": \"#/components/schemas/{res}\" }}"
                    );
                    out.push_str("              }\n");
                }
            }
            out.push_str("            }\n");
            out.push_str("          },\n");
            out.push_str("          \"default\": {\n");
            out.push_str("            \"description\": \"Error\",\n");
            out.push_str("            \"content\": {\n");
            out.push_str("              \"application/json\": {\n");
            out.push_str(
                "                \"schema\": { \"$ref\": \"#/components/schemas/ApiErrorEnvelope\" }\n",
            );
            out.push_str("              }\n");
            out.push_str("            }\n");
            out.push_str("          }\n");
            out.push_str("        }\n");

            let comma = if o_idx + 1 < ops.len() { "," } else { "" };
            let _ = writeln!(out, "      }}{comma}");
        }
        let comma = if p_idx + 1 < unique_paths.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(out, "    }}{comma}");
    }
    out.push_str("  },\n");

    out.push_str("  \"components\": {\n");
    out.push_str("    \"schemas\": {\n");
    let total_schemas = schema.enums.len() + schema.models.len();
    let mut emitted = 0usize;

    for en in &schema.enums {
        emitted += 1;
        let _ = writeln!(out, "      {}: {{", json_str(&en.name));
        out.push_str("        \"type\": \"string\",\n");
        let vals: Vec<String> = en.values.iter().map(|v| json_str(v)).collect();
        let _ = writeln!(out, "        \"enum\": [{}]", vals.join(", "));
        let comma = if emitted < total_schemas { "," } else { "" };
        let _ = writeln!(out, "      }}{comma}");
    }

    for model in &schema.models {
        emitted += 1;
        let _ = writeln!(out, "      {}: {{", json_str(&model.name));
        out.push_str("        \"type\": \"object\",\n");
        let req_fields: Vec<String> = model
            .fields
            .iter()
            .filter(|f| f.required)
            .map(|f| json_str(&f.name))
            .collect();
        if !req_fields.is_empty() {
            let _ = writeln!(out, "        \"required\": [{}],", req_fields.join(", "));
        }
        out.push_str("        \"properties\": {\n");
        for (f_idx, f) in model.fields.iter().enumerate() {
            let f_comma = if f_idx + 1 < model.fields.len() {
                ","
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "          {}: {}{f_comma}",
                json_str(&f.name),
                openapi_type_inline(schema, &f.ty)
            );
        }
        out.push_str("        }\n");
        let comma = if emitted < total_schemas { "," } else { "" };
        let _ = writeln!(out, "      }}{comma}");
    }

    out.push_str("    }\n");
    out.push_str("  }\n");
    out.push_str("}\n");

    out
}

fn openapi_type_inline(schema: &HttpSchema, ty: &str) -> String {
    match ty {
        "string" => "{ \"type\": \"string\" }".to_owned(),
        "bool" => "{ \"type\": \"boolean\" }".to_owned(),
        "u16" | "u32" | "i32" => "{ \"type\": \"integer\", \"format\": \"int32\" }".to_owned(),
        "u64" | "i64" => "{ \"type\": \"integer\", \"format\": \"int64\" }".to_owned(),
        "f64" => "{ \"type\": \"number\", \"format\": \"double\" }".to_owned(),
        "any" => "{}".to_owned(),
        other => {
            if let Some(inner) = other
                .strip_prefix("list<")
                .and_then(|s| s.strip_suffix('>'))
            {
                format!(
                    "{{ \"type\": \"array\", \"items\": {} }}",
                    openapi_type_inline(schema, inner)
                )
            } else if let Some(inner) = other.strip_prefix("map<").and_then(|s| s.strip_suffix('>'))
            {
                format!(
                    "{{ \"type\": \"object\", \"additionalProperties\": {} }}",
                    openapi_type_inline(schema, inner)
                )
            } else if schema.is_enum(other) || schema.is_model(other) {
                format!("{{ \"$ref\": \"#/components/schemas/{other}\" }}")
            } else {
                "{}".to_owned()
            }
        }
    }
}

fn json_str(s: &str) -> String {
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
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
