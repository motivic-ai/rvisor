use crate::client::{AdminClient, Client, append_tenant_query, ensure_success};
use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};

/// Maximum length of a cron trigger name (DNS-label shaped, `[a-z0-9-]`).
pub const MAX_TRIGGER_NAME_LEN: usize = 63;

/// Maximum length in bytes of a cron expression string.
pub const MAX_CRON_EXPR_LEN: usize = 256;

/// Maximum length in bytes of `target_function`, `target_image`, or `spec_digest`.
pub const MAX_CRON_TARGET_LEN: usize = 512;

/// Validate a canonical opaque cron trigger ID (`cron-<20 Crockford base32>`).
pub fn validate_cron_trigger_id(id: &str) -> Result<String> {
    rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_CRON, id)
        .map_err(|err| Error::InvalidInput(format!("invalid cron trigger id `{id}`: {err}")))?;
    Ok(id.to_owned())
}

/// Validate a cron trigger name: `1..=63` ASCII `[a-z0-9-]`, starting and ending with `[a-z0-9]`.
pub fn validate_cron_trigger_name(name: &str) -> Result<String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_TRIGGER_NAME_LEN {
        return Err(Error::InvalidInput(format!(
            "trigger name must be 1..={MAX_TRIGGER_NAME_LEN} characters"
        )));
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return Err(Error::InvalidInput(
            "trigger name must start and end with `[a-z0-9]`".into(),
        ));
    }
    if !bytes.iter().all(|&b| is_alnum(b) || b == b'-') {
        return Err(Error::InvalidInput(
            "trigger name may contain only `[a-z0-9-]`".into(),
        ));
    }
    Ok(name.to_owned())
}

fn validate_cron_expr_basic(raw: &str) -> Result<String> {
    if raw.len() > MAX_CRON_EXPR_LEN {
        return Err(Error::InvalidInput(format!(
            "cron expression must be at most {MAX_CRON_EXPR_LEN} bytes"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(
            "cron expression must not be empty".into(),
        ));
    }
    if trimmed
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || !b.is_ascii())
    {
        return Err(Error::InvalidInput(
            "cron expression must contain only printable ASCII characters".into(),
        ));
    }
    let field_count = trimmed.split(' ').filter(|s| !s.is_empty()).count();
    if field_count != 5 {
        return Err(Error::InvalidInput(format!(
            "cron expression must have exactly 5 fields (minute hour dom month dow), got {field_count}"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_target(opt: &Option<String>, field: &str) -> Result<()> {
    if let Some(raw) = opt {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(Error::InvalidInput(format!(
                "`{field}` must not contain control characters"
            )));
        }
        if raw.len() > MAX_CRON_TARGET_LEN {
            return Err(Error::InvalidInput(format!(
                "`{field}` must be at most {MAX_CRON_TARGET_LEN} bytes"
            )));
        }
        if raw.trim().is_empty() {
            return Err(Error::InvalidInput(format!(
                "`{field}` must not be empty when specified"
            )));
        }
    }
    Ok(())
}

/// Cron trigger record returned by `/v1/triggers/cron*` and `/internal/v1/triggers/cron`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CronTrigger {
    pub id: String,
    pub tenant_id: u64,
    pub name: String,
    pub expr: String,
    pub target_function: Option<String>,
    pub target_image: Option<String>,
    pub spec_digest: Option<String>,
    pub command: Option<Vec<String>>,
    pub at_least_once: bool,
    pub cancel_existing_run: bool,
    pub enabled: bool,
    pub next_firing_unix_ms: Option<u64>,
    pub last_fired_unix_ms: Option<u64>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl CronTrigger {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("expr".into(), JsonValue::from(self.expr.as_str()));
        obj.insert(
            "target_function".into(),
            match &self.target_function {
                Some(s) => JsonValue::from(s.as_str()),
                None => JsonValue::Null,
            },
        );
        obj.insert(
            "target_image".into(),
            match &self.target_image {
                Some(s) => JsonValue::from(s.as_str()),
                None => JsonValue::Null,
            },
        );
        obj.insert(
            "spec_digest".into(),
            match &self.spec_digest {
                Some(s) => JsonValue::from(s.as_str()),
                None => JsonValue::Null,
            },
        );
        if let Some(ref cmd) = self.command {
            obj.insert(
                "command".into(),
                JsonValue::Array(cmd.iter().map(|s| JsonValue::from(s.as_str())).collect()),
            );
        }
        obj.insert("at_least_once".into(), JsonValue::from(self.at_least_once));
        obj.insert(
            "cancel_existing_run".into(),
            JsonValue::from(self.cancel_existing_run),
        );
        obj.insert("enabled".into(), JsonValue::from(self.enabled));
        obj.insert(
            "next_firing_unix_ms".into(),
            match self.next_firing_unix_ms {
                Some(ts) => JsonValue::from(ts),
                None => JsonValue::Null,
            },
        );
        obj.insert(
            "last_fired_unix_ms".into(),
            match self.last_fired_unix_ms {
                Some(ts) => JsonValue::from(ts),
                None => JsonValue::Null,
            },
        );
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for cron trigger".into()))?;
        let id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `id` in cron trigger".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in cron trigger".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `name` in cron trigger".into()))?
            .to_owned();
        let expr = obj
            .get("expr")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `expr` in cron trigger".into()))?
            .to_owned();
        let target_function = obj
            .get("target_function")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let target_image = obj
            .get("target_image")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let spec_digest = obj
            .get("spec_digest")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let command = match obj.get("command") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item.as_str().ok_or_else(|| {
                        Error::Protocol("non-string entry in cron trigger `command`".into())
                    })?;
                    out.push(s.to_owned());
                }
                Some(out)
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "expected array for `command` in cron trigger".into(),
                ));
            }
        };
        let at_least_once = obj
            .get("at_least_once")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `at_least_once` in cron trigger".into()))?;
        let cancel_existing_run = obj
            .get("cancel_existing_run")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| {
                Error::Protocol("missing `cancel_existing_run` in cron trigger".into())
            })?;
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `enabled` in cron trigger".into()))?;
        let next_firing_unix_ms = obj.get("next_firing_unix_ms").and_then(JsonValue::as_u64);
        let last_fired_unix_ms = obj.get("last_fired_unix_ms").and_then(JsonValue::as_u64);
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);

        Ok(Self {
            id,
            tenant_id,
            name,
            expr,
            target_function,
            target_image,
            spec_digest,
            command,
            at_least_once,
            cancel_existing_run,
            enabled,
            next_firing_unix_ms,
            last_fired_unix_ms,
            created_at_unix_ms,
            updated_at_unix_ms,
        })
    }
}

/// Response from `GET /v1/triggers/cron` and `GET /internal/v1/triggers/cron`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CronTriggerList {
    pub triggers: Vec<CronTrigger>,
}

impl CronTriggerList {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "triggers".into(),
            JsonValue::Array(
                self.triggers
                    .iter()
                    .map(CronTrigger::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for cron trigger list".into()))?;
        let triggers = obj
            .get("triggers")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `triggers` array".into()))?
            .iter()
            .map(CronTrigger::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { triggers })
    }
}

/// Response from `DELETE /v1/triggers/cron/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteCronTriggerResponse {
    pub deleted: bool,
    pub id: String,
}

impl DeleteCronTriggerResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete cron trigger response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `id` in delete cron trigger response".into()))?
            .to_owned();
        Ok(Self { deleted, id })
    }
}

/// Request payload for `POST /v1/triggers/cron`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateCronTriggerRequest {
    pub name: String,
    pub expr: String,
    pub target_function: Option<String>,
    pub target_image: Option<String>,
    pub spec_digest: Option<String>,
    pub command: Option<Vec<String>>,
    pub at_least_once: Option<bool>,
    pub cancel_existing_run: Option<bool>,
    pub enabled: Option<bool>,
    pub tenant_id: Option<u64>,
}

impl CreateCronTriggerRequest {
    pub fn new(name: impl Into<String>, expr: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            expr: expr.into(),
            target_function: None,
            target_image: None,
            spec_digest: None,
            command: None,
            at_least_once: None,
            cancel_existing_run: None,
            enabled: None,
            tenant_id: None,
        }
    }

    pub fn with_target_function(mut self, target_function: impl Into<String>) -> Self {
        self.target_function = Some(target_function.into());
        self
    }

    pub fn with_target_image(mut self, target_image: impl Into<String>) -> Self {
        self.target_image = Some(target_image.into());
        self
    }

    pub fn with_spec_digest(mut self, spec_digest: impl Into<String>) -> Self {
        self.spec_digest = Some(spec_digest.into());
        self
    }

    pub fn with_command<I, S>(mut self, command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.command = Some(command.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_at_least_once(mut self, at_least_once: bool) -> Self {
        self.at_least_once = Some(at_least_once);
        self
    }

    pub fn with_cancel_existing_run(mut self, cancel_existing_run: bool) -> Self {
        self.cancel_existing_run = Some(cancel_existing_run);
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    pub fn with_tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        let name = validate_cron_trigger_name(&self.name)?;
        let expr = validate_cron_expr_basic(&self.expr)?;
        validate_optional_target(&self.target_function, "target_function")?;
        validate_optional_target(&self.target_image, "target_image")?;
        validate_optional_target(&self.spec_digest, "spec_digest")?;
        if self.target_function.is_none()
            && self.target_image.is_none()
            && self.spec_digest.is_none()
        {
            return Err(Error::InvalidInput(
                "at least one of `target_function`, `target_image`, or `spec_digest` must be specified"
                    .into(),
            ));
        }
        if matches!(self.tenant_id, Some(0)) {
            return Err(Error::InvalidInput("`tenant_id` must be non-zero".into()));
        }

        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(name.as_str()));
        obj.insert("expr".into(), JsonValue::from(expr.as_str()));
        if let Some(ref v) = self.target_function {
            obj.insert("target_function".into(), JsonValue::from(v.trim()));
        }
        if let Some(ref v) = self.target_image {
            obj.insert("target_image".into(), JsonValue::from(v.trim()));
        }
        if let Some(ref v) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(v.trim()));
        }
        if let Some(ref cmd) = self.command {
            obj.insert(
                "command".into(),
                JsonValue::Array(cmd.iter().map(|s| JsonValue::from(s.as_str())).collect()),
            );
        }
        if let Some(v) = self.at_least_once {
            obj.insert("at_least_once".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cancel_existing_run {
            obj.insert("cancel_existing_run".into(), JsonValue::from(v));
        }
        if let Some(v) = self.enabled {
            obj.insert("enabled".into(), JsonValue::from(v));
        }
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request payload for `PATCH /v1/triggers/cron/<name>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UpdateCronTriggerRequest {
    pub expr: Option<String>,
    pub target_function: Option<Option<String>>,
    pub target_image: Option<Option<String>>,
    pub spec_digest: Option<Option<String>>,
    pub at_least_once: Option<bool>,
    pub cancel_existing_run: Option<bool>,
    pub enabled: Option<bool>,
}

impl UpdateCronTriggerRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_expr(mut self, expr: impl Into<String>) -> Self {
        self.expr = Some(expr.into());
        self
    }

    pub fn with_target_function(mut self, target_function: impl Into<String>) -> Self {
        self.target_function = Some(Some(target_function.into()));
        self
    }

    pub fn clear_target_function(mut self) -> Self {
        self.target_function = Some(None);
        self
    }

    pub fn with_target_image(mut self, target_image: impl Into<String>) -> Self {
        self.target_image = Some(Some(target_image.into()));
        self
    }

    pub fn clear_target_image(mut self) -> Self {
        self.target_image = Some(None);
        self
    }

    pub fn with_spec_digest(mut self, spec_digest: impl Into<String>) -> Self {
        self.spec_digest = Some(Some(spec_digest.into()));
        self
    }

    pub fn clear_spec_digest(mut self) -> Self {
        self.spec_digest = Some(None);
        self
    }

    pub fn with_at_least_once(mut self, at_least_once: bool) -> Self {
        self.at_least_once = Some(at_least_once);
        self
    }

    pub fn with_cancel_existing_run(mut self, cancel_existing_run: bool) -> Self {
        self.cancel_existing_run = Some(cancel_existing_run);
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        let expr = match self.expr.as_deref() {
            Some(raw) => Some(validate_cron_expr_basic(raw)?),
            None => None,
        };
        if let Some(ref opt) = self.target_function {
            validate_optional_target(opt, "target_function")?;
        }
        if let Some(ref opt) = self.target_image {
            validate_optional_target(opt, "target_image")?;
        }
        if let Some(ref opt) = self.spec_digest {
            validate_optional_target(opt, "spec_digest")?;
        }

        let mut obj = JsonObject::new();
        if let Some(ref e) = expr {
            obj.insert("expr".into(), JsonValue::from(e.as_str()));
        }
        if let Some(ref opt) = self.target_function {
            obj.insert(
                "target_function".into(),
                match opt {
                    Some(s) => JsonValue::from(s.trim()),
                    None => JsonValue::Null,
                },
            );
        }
        if let Some(ref opt) = self.target_image {
            obj.insert(
                "target_image".into(),
                match opt {
                    Some(s) => JsonValue::from(s.trim()),
                    None => JsonValue::Null,
                },
            );
        }
        if let Some(ref opt) = self.spec_digest {
            obj.insert(
                "spec_digest".into(),
                match opt {
                    Some(s) => JsonValue::from(s.trim()),
                    None => JsonValue::Null,
                },
            );
        }
        if let Some(v) = self.at_least_once {
            obj.insert("at_least_once".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cancel_existing_run {
            obj.insert("cancel_existing_run".into(), JsonValue::from(v));
        }
        if let Some(v) = self.enabled {
            obj.insert("enabled".into(), JsonValue::from(v));
        }
        Ok(JsonValue::Object(obj))
    }
}

impl Client {
    /// `POST /v1/triggers/cron` — create a tenant-scoped cron trigger.
    pub fn create_cron_trigger(&self, req: &CreateCronTriggerRequest) -> Result<CronTrigger> {
        let path = "/v1/triggers/cron";
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CronTrigger::from_json_value(&val)
    }

    /// `GET /v1/triggers/cron[?tenant_id=<id>]` — list cron triggers visible to the caller.
    pub fn list_cron_triggers(&self, tenant_id: Option<u64>) -> Result<CronTriggerList> {
        let path = append_tenant_query("/v1/triggers/cron".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CronTriggerList::from_json_value(&val)
    }

    /// `GET /v1/triggers/cron/<id>[?tenant_id=<id>]` — fetch one cron trigger.
    pub fn get_cron_trigger(&self, id: &str, tenant_id: Option<u64>) -> Result<CronTrigger> {
        let seg = validate_cron_trigger_id(id)?;
        let path = append_tenant_query(format!("/v1/triggers/cron/{seg}"), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CronTrigger::from_json_value(&val)
    }

    /// `PATCH /v1/triggers/cron/<id>[?tenant_id=<id>]` — atomically patch a cron trigger.
    pub fn update_cron_trigger(
        &self,
        id: &str,
        req: &UpdateCronTriggerRequest,
        tenant_id: Option<u64>,
    ) -> Result<CronTrigger> {
        let seg = validate_cron_trigger_id(id)?;
        let path = append_tenant_query(format!("/v1/triggers/cron/{seg}"), tenant_id)?;
        let payload = req.to_json_value()?.to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PATCH", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CronTrigger::from_json_value(&val)
    }

    /// `DELETE /v1/triggers/cron/<id>[?tenant_id=<id>]` — delete a cron trigger.
    pub fn delete_cron_trigger(
        &self,
        id: &str,
        tenant_id: Option<u64>,
    ) -> Result<DeleteCronTriggerResponse> {
        let seg = validate_cron_trigger_id(id)?;
        let path = append_tenant_query(format!("/v1/triggers/cron/{seg}"), tenant_id)?;
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteCronTriggerResponse::from_json_value(&val)
    }
}

impl AdminClient {
    /// `GET /internal/v1/triggers/cron[?tenant_id=<id>]` — admin-only discovery listing cron triggers across tenants.
    pub fn list_internal_cron_triggers(&self, tenant_id: Option<u64>) -> Result<CronTriggerList> {
        let path = append_tenant_query("/internal/v1/triggers/cron".to_owned(), tenant_id)?;
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CronTriggerList::from_json_value(&val)
    }
}
