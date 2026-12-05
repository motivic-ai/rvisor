use crate::client::{Client, ensure_success};
use crate::error::Result;
use crate::generated::percent_encode_segment;
use crate::json::parse_json;
use crate::secrets::{
    ListSecretsQuery, PutSecretRequest, SecretListResponse, SecretMetadata, validate_secret_name,
};
use crate::types::DeleteResponse;

impl Client {
    /// `PUT /v1/secrets/{name}` — create or update a tenant secret.
    pub fn put_secret(&self, name: &str, req: &PutSecretRequest) -> Result<SecretMetadata> {
        let valid_name = validate_secret_name(name)?;
        let payload = req.to_json_value()?.to_json_string();
        let path = format!("/v1/secrets/{}", percent_encode_segment(valid_name));
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("PUT", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        SecretMetadata::from_json_value(&val)
    }

    /// `GET /v1/secrets/{name}` — fetch metadata for a tenant secret (never returns secret value).
    pub fn get_secret(&self, name: &str) -> Result<SecretMetadata> {
        let valid_name = validate_secret_name(name)?;
        let path = format!("/v1/secrets/{}", percent_encode_segment(valid_name));
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        SecretMetadata::from_json_value(&val)
    }

    /// `GET /v1/secrets[?cursor=...&limit=...]` — list tenant secret metadata.
    pub fn list_secrets(&self, query: &ListSecretsQuery) -> Result<SecretListResponse> {
        let path = query.to_path();
        let resp = self.http()?.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        SecretListResponse::from_json_value(&val)
    }

    /// `DELETE /v1/secrets/{name}` — delete a tenant secret.
    pub fn delete_secret(&self, name: &str) -> Result<DeleteResponse> {
        let valid_name = validate_secret_name(name)?;
        let path = format!("/v1/secrets/{}", percent_encode_segment(valid_name));
        let resp = self.http()?.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteResponse::from_json_value(&val)
    }
}
