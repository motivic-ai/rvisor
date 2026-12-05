//! Zero-dependency parser and validator for the single-source HTTP `/v1/*` schema
//! (`schema/rvisor_http.toml`).

use std::collections::{HashMap, HashSet};

/// Wire body encoding for an HTTP endpoint request or response.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BodyFormat {
    Json,
    Bytes,
    Ndjson,
}

impl BodyFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Bytes => "bytes",
            Self::Ndjson => "ndjson",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "json" => Ok(Self::Json),
            "bytes" => Ok(Self::Bytes),
            "ndjson" => Ok(Self::Ndjson),
            other => Err(format!(
                "invalid body format `{other}` (expected `json`, `bytes`, or `ndjson`)"
            )),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpSchema {
    pub api_name: String,
    pub api_version: String,
    pub api_title: String,
    pub base_path: String,
    pub enums: Vec<HttpEnumDef>,
    pub models: Vec<HttpModelDef>,
    pub endpoints: Vec<HttpEndpointDef>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpEnumDef {
    pub name: String,
    pub values: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpFieldDef {
    pub name: String,
    pub ty: String,
    pub required: bool,
    pub default: Option<String>,
    pub doc: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpModelDef {
    pub name: String,
    pub fields: Vec<HttpFieldDef>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpParamDef {
    pub name: String,
    pub ty: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpEndpointDef {
    pub name: String,
    pub method: String,
    pub path: String,
    pub tag: String,
    pub summary: String,
    pub path_params: Vec<HttpParamDef>,
    pub query_params: Vec<HttpParamDef>,
    pub request: Option<String>,
    pub request_format: BodyFormat,
    pub response: Option<String>,
    pub response_format: BodyFormat,
    pub idempotent: bool,
}

impl HttpSchema {
    pub fn is_enum(&self, ty: &str) -> bool {
        self.enums.iter().any(|e| e.name == ty)
    }

    pub fn is_model(&self, ty: &str) -> bool {
        self.models.iter().any(|m| m.name == ty)
    }
}

/// Parse and validate a declarative HTTP schema (`schema/rvisor_http.toml`).
pub fn parse_http_schema(raw: &str) -> Result<HttpSchema, String> {
    let mut api_name = String::from("rvisor");
    let mut api_version = String::from("1.0.0");
    let mut api_title = String::from("rvisor HTTP API");
    let mut base_path = String::from("/v1");
    let mut enums = Vec::new();
    let mut models = Vec::new();
    let mut endpoints = Vec::new();

    enum EndpointList {
        None,
        PathParams,
        QueryParams,
    }

    enum Section {
        None,
        Api,
        Enum(HttpEnumDef),
        Model(HttpModelDef),
        Endpoint(HttpEndpointDef, EndpointList),
    }

    let flush = |sec: Section,
                 enums: &mut Vec<HttpEnumDef>,
                 models: &mut Vec<HttpModelDef>,
                 endpoints: &mut Vec<HttpEndpointDef>| {
        match sec {
            Section::Enum(e) => enums.push(e),
            Section::Model(m) => models.push(m),
            Section::Endpoint(ep, _) => endpoints.push(ep),
            Section::None | Section::Api => {}
        }
    };

    let mut cur = Section::None;
    for (line_idx, raw_line) in raw.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[api]" {
            flush(cur, &mut enums, &mut models, &mut endpoints);
            cur = Section::Api;
            continue;
        }
        if line == "[[enum]]" {
            flush(cur, &mut enums, &mut models, &mut endpoints);
            cur = Section::Enum(HttpEnumDef {
                name: String::new(),
                values: Vec::new(),
            });
            continue;
        }
        if line == "[[model]]" {
            flush(cur, &mut enums, &mut models, &mut endpoints);
            cur = Section::Model(HttpModelDef {
                name: String::new(),
                fields: Vec::new(),
            });
            continue;
        }
        if line == "[[endpoint]]" {
            flush(cur, &mut enums, &mut models, &mut endpoints);
            cur = Section::Endpoint(
                HttpEndpointDef {
                    name: String::new(),
                    method: String::new(),
                    path: String::new(),
                    tag: String::from("default"),
                    summary: String::new(),
                    path_params: Vec::new(),
                    query_params: Vec::new(),
                    request: None,
                    request_format: BodyFormat::Json,
                    response: None,
                    response_format: BodyFormat::Json,
                    idempotent: false,
                },
                EndpointList::None,
            );
            continue;
        }

        match &mut cur {
            Section::Api => {
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "name" => api_name = unquote(v, line_no)?,
                        "version" => api_version = unquote(v, line_no)?,
                        "title" => api_title = unquote(v, line_no)?,
                        "base_path" => base_path = unquote(v, line_no)?,
                        _ => {}
                    }
                }
            }
            Section::Enum(en) => {
                if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "name" => en.name = unquote(v, line_no)?,
                        "values" => en.values = parse_string_array(v, line_no)?,
                        _ => {}
                    }
                }
            }
            Section::Model(model) => {
                if line.starts_with('{') {
                    model.fields.push(parse_field_table(line, line_no)?);
                } else if line == "]" {
                    // End of `fields = [`
                } else if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if k == "name" {
                        model.name = unquote(v, line_no)?;
                    } else if k == "fields"
                        && let Some(inner) = v.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                    {
                        let inner = inner.trim();
                        if !inner.is_empty() {
                            for item in split_top_level_braced(inner) {
                                model.fields.push(parse_field_table(item, line_no)?);
                            }
                        }
                    }
                }
            }
            Section::Endpoint(ep, active_list) => {
                if line == "]" {
                    *active_list = EndpointList::None;
                } else if line.starts_with('{') {
                    let param = parse_param_table(line, line_no)?;
                    match active_list {
                        EndpointList::PathParams => ep.path_params.push(param),
                        EndpointList::QueryParams => ep.query_params.push(param),
                        EndpointList::None => {
                            return Err(format!(
                                "line {line_no}: unexpected inline table outside path_params/query_params"
                            ));
                        }
                    }
                } else if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    match k {
                        "name" => ep.name = unquote(v, line_no)?,
                        "method" => ep.method = unquote(v, line_no)?,
                        "path" => ep.path = unquote(v, line_no)?,
                        "tag" => ep.tag = unquote(v, line_no)?,
                        "summary" => ep.summary = unquote(v, line_no)?,
                        "request" => ep.request = Some(unquote(v, line_no)?),
                        "request_format" => {
                            ep.request_format = BodyFormat::parse(&unquote(v, line_no)?)
                                .map_err(|e| format!("line {line_no}: {e}"))?;
                        }
                        "response" => ep.response = Some(unquote(v, line_no)?),
                        "response_format" => {
                            ep.response_format = BodyFormat::parse(&unquote(v, line_no)?)
                                .map_err(|e| format!("line {line_no}: {e}"))?;
                        }
                        "idempotent" => ep.idempotent = parse_bool(v, line_no)?,
                        "path_params" => {
                            if v == "[]" {
                                *active_list = EndpointList::None;
                            } else {
                                *active_list = EndpointList::PathParams;
                            }
                        }
                        "query_params" => {
                            if v == "[]" {
                                *active_list = EndpointList::None;
                            } else {
                                *active_list = EndpointList::QueryParams;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Section::None => {}
        }
    }
    flush(cur, &mut enums, &mut models, &mut endpoints);

    let schema = HttpSchema {
        api_name,
        api_version,
        api_title,
        base_path,
        enums,
        models,
        endpoints,
    };
    validate_http_schema(&schema)?;
    Ok(schema)
}

fn validate_http_schema(schema: &HttpSchema) -> Result<(), String> {
    let mut type_names = HashSet::new();
    for en in &schema.enums {
        if en.name.is_empty() {
            return Err("enum is missing a name".to_owned());
        }
        if !type_names.insert(en.name.as_str()) {
            return Err(format!("duplicate type name `{}`", en.name));
        }
        if en.values.is_empty() {
            return Err(format!("enum `{}` must have at least one value", en.name));
        }
        let mut seen_vals = HashSet::new();
        for v in &en.values {
            if !seen_vals.insert(v.as_str()) {
                return Err(format!("duplicate enum value `{v}` in `{}`", en.name));
            }
        }
    }

    for model in &schema.models {
        if model.name.is_empty() {
            return Err("model is missing a name".to_owned());
        }
        if !type_names.insert(model.name.as_str()) {
            return Err(format!("duplicate type name `{}`", model.name));
        }
        let mut seen_fields = HashSet::new();
        for f in &model.fields {
            if f.name.is_empty() {
                return Err(format!("model `{}` has a field without a name", model.name));
            }
            if !seen_fields.insert(f.name.as_str()) {
                return Err(format!(
                    "duplicate field `{}` in model `{}`",
                    f.name, model.name
                ));
            }
        }
    }

    for model in &schema.models {
        for f in &model.fields {
            validate_type_ref(schema, &f.ty)
                .map_err(|e| format!("model `{}.{}`: {e}", model.name, f.name))?;
        }
    }

    let mut seen_ep_names = HashSet::new();
    let mut seen_routes: HashSet<(&str, String)> = HashSet::new();
    let mut path_templates: HashMap<String, &str> = HashMap::new();
    for ep in &schema.endpoints {
        if ep.name.is_empty() {
            return Err("endpoint is missing a name".to_owned());
        }
        if !seen_ep_names.insert(ep.name.as_str()) {
            return Err(format!("duplicate endpoint name `{}`", ep.name));
        }
        if !matches!(
            ep.method.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE"
        ) {
            return Err(format!(
                "endpoint `{}` has invalid HTTP method `{}`",
                ep.name, ep.method
            ));
        }
        if !ep.path.starts_with('/') {
            return Err(format!(
                "endpoint `{}` path `{}` must start with `/`",
                ep.name, ep.path
            ));
        }
        let norm_path = normalize_path_template(&ep.path);
        if let Some(prev_path) = path_templates.get(&norm_path)
            && *prev_path != ep.path.as_str()
        {
            return Err(format!(
                "endpoint `{}` path `{}` collides with `{prev_path}` (use identical path parameter names)",
                ep.name, ep.path
            ));
        }
        path_templates.insert(norm_path.clone(), ep.path.as_str());
        if !seen_routes.insert((ep.method.as_str(), norm_path)) {
            return Err(format!("duplicate route `{} {}`", ep.method, ep.path));
        }

        let placeholders = extract_path_placeholders(&ep.path);
        let declared: Vec<&str> = ep.path_params.iter().map(|p| p.name.as_str()).collect();
        if placeholders != declared {
            return Err(format!(
                "endpoint `{}` path placeholders {:?} do not match declared path_params {:?}",
                ep.name, placeholders, declared
            ));
        }
        for p in &ep.path_params {
            validate_scalar_type(schema, &p.ty)
                .map_err(|e| format!("endpoint `{}` path param `{}`: {e}", ep.name, p.name))?;
        }
        for q in &ep.query_params {
            validate_scalar_type(schema, &q.ty)
                .map_err(|e| format!("endpoint `{}` query param `{}`: {e}", ep.name, q.name))?;
        }
        match ep.request_format {
            BodyFormat::Json => {
                if let Some(req) = &ep.request
                    && !schema.is_model(req)
                {
                    return Err(format!(
                        "endpoint `{}` references unknown request model `{req}`",
                        ep.name
                    ));
                }
            }
            BodyFormat::Bytes => {
                if ep.request.is_some() {
                    return Err(format!(
                        "endpoint `{}` with `request_format = \"bytes\"` must not specify a `request` model",
                        ep.name
                    ));
                }
            }
            BodyFormat::Ndjson => {
                return Err(format!(
                    "endpoint `{}`: `request_format = \"ndjson\"` is not supported",
                    ep.name
                ));
            }
        }
        match ep.response_format {
            BodyFormat::Json => {
                let Some(res) = &ep.response else {
                    return Err(format!(
                        "endpoint `{}` with `response_format = \"json\"` must specify a `response` model",
                        ep.name
                    ));
                };
                if !schema.is_model(res) {
                    return Err(format!(
                        "endpoint `{}` references unknown response model `{res}`",
                        ep.name
                    ));
                }
            }
            BodyFormat::Bytes => {
                if ep.response.is_some() {
                    return Err(format!(
                        "endpoint `{}` with `response_format = \"bytes\"` must not specify a `response` model",
                        ep.name
                    ));
                }
            }
            BodyFormat::Ndjson => {
                let Some(res) = &ep.response else {
                    return Err(format!(
                        "endpoint `{}` with `response_format = \"ndjson\"` must specify a `response` model",
                        ep.name
                    ));
                };
                if !schema.is_model(res) {
                    return Err(format!(
                        "endpoint `{}` references unknown NDJSON response model `{res}`",
                        ep.name
                    ));
                }
            }
        }
    }

    Ok(())
}

fn validate_scalar_type(schema: &HttpSchema, ty: &str) -> Result<(), String> {
    if matches!(
        ty,
        "string" | "bool" | "u16" | "u32" | "u64" | "i32" | "i64" | "f64"
    ) || schema.is_enum(ty)
    {
        Ok(())
    } else {
        Err(format!("unsupported parameter type `{ty}`"))
    }
}

fn validate_type_ref(schema: &HttpSchema, ty: &str) -> Result<(), String> {
    if matches!(
        ty,
        "string" | "bool" | "u16" | "u32" | "u64" | "i32" | "i64" | "f64" | "any"
    ) || schema.is_enum(ty)
        || schema.is_model(ty)
    {
        return Ok(());
    }
    if let Some(inner) = ty.strip_prefix("list<").and_then(|s| s.strip_suffix('>')) {
        return validate_type_ref(schema, inner);
    }
    if let Some(inner) = ty.strip_prefix("map<").and_then(|s| s.strip_suffix('>')) {
        return validate_type_ref(schema, inner);
    }
    Err(format!("unknown type `{ty}`"))
}

fn normalize_path_template(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        out.push_str("{}");
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            return out;
        };
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn extract_path_placeholders(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            break;
        };
        out.push(&after[..end]);
        rest = &after[end + 1..];
    }
    out
}

fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escape = false;
    for (idx, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escape = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote(s: &str, line_no: usize) -> Result<String, String> {
    let s = s.trim().trim_end_matches(',').trim();
    let inner = s
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or_else(|| format!("line {line_no}: expected quoted string, got `{s}`"))?;
    Ok(inner.replace("\\\"", "\"").replace("\\\\", "\\"))
}

fn parse_bool(s: &str, line_no: usize) -> Result<bool, String> {
    match s.trim().trim_end_matches(',').trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("line {line_no}: expected bool, got `{other}`")),
    }
}

fn parse_string_array(s: &str, line_no: usize) -> Result<Vec<String>, String> {
    let inner = s
        .trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(|| format!("line {line_no}: expected string array, got `{s}`"))?;
    let mut values = Vec::new();
    for part in split_top_level(inner, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        values.push(unquote(part, line_no)?);
    }
    Ok(values)
}

fn parse_field_table(line: &str, line_no: usize) -> Result<HttpFieldDef, String> {
    let inner = line
        .trim()
        .trim_end_matches(',')
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| format!("line {line_no}: bad field table: {line}"))?;
    let mut name = String::new();
    let mut ty = String::new();
    let mut required = false;
    let mut default = None;
    let mut doc = None;
    for part in split_top_level(inner, ',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "name" => name = unquote(v, line_no)?,
            "ty" => ty = unquote(v, line_no)?,
            "required" => required = parse_bool(v, line_no)?,
            "default" => default = Some(unquote(v, line_no)?),
            "doc" => doc = Some(unquote(v, line_no)?),
            _ => {}
        }
    }
    Ok(HttpFieldDef {
        name,
        ty,
        required,
        default,
        doc,
    })
}

fn parse_param_table(line: &str, line_no: usize) -> Result<HttpParamDef, String> {
    let inner = line
        .trim()
        .trim_end_matches(',')
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| format!("line {line_no}: bad param table: {line}"))?;
    let mut name = String::new();
    let mut ty = String::new();
    for part in split_top_level(inner, ',') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim() {
            "name" => name = unquote(v, line_no)?,
            "ty" => ty = unquote(v, line_no)?,
            _ => {}
        }
    }
    Ok(HttpParamDef { name, ty })
}

fn split_top_level(s: &str, delim: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut escape = false;
    let mut start = 0;
    for (idx, ch) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escape = true,
            '"' => in_quotes = !in_quotes,
            c if c == delim && !in_quotes => {
                out.push(&s[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn split_top_level_braced(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut escape = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in s.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escape = true,
            '"' => in_quotes = !in_quotes,
            '{' if !in_quotes => depth += 1,
            '}' if !in_quotes => depth = depth.saturating_sub(1),
            ',' if !in_quotes && depth == 0 => {
                let piece = s[start..idx].trim();
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Convert a snake_case or kebab-case or colon-separated wire value into PascalCase.
pub(crate) fn to_pascal(s: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in s.chars() {
        if ch == '_' || ch == '-' || ch == ':' || ch == '/' {
            cap = true;
        } else if cap {
            out.push(ch.to_ascii_uppercase());
            cap = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Convert a snake_case identifier into camelCase.
pub(crate) fn to_camel(s: &str) -> String {
    let mut out = String::new();
    let mut cap = false;
    for (idx, ch) in s.chars().enumerate() {
        if ch == '_' || ch == '-' {
            if idx > 0 {
                cap = true;
            }
        } else if cap {
            out.push(ch.to_ascii_uppercase());
            cap = false;
        } else {
            out.push(ch);
        }
    }
    out
}
