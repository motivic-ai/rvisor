use std::collections::BTreeMap;
use std::fmt;

use rvisor_protocol::TenantId;

use super::codec::{base64_decode, json};
use super::config::ApiClientConfig;
use super::http::HttpApiClient;
use super::parsers::{
    api_error, normalize_cache_key, optional_str, optional_u64, parse_error_envelope, required_str,
};
use super::types::ApiClientError;

// ===========================================================================
// 6. `HttpCertFetchClient`: Internal Certificate Material Fetch
// ===========================================================================

/// Certificate chain + private key returned by `POST /v1/internal/ingress/certs/fetch`.
///
/// The private key bytes are strictly redacted in [`fmt::Debug`].
#[derive(Clone, Eq, PartialEq)]
pub struct FetchedCertMaterial {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub cert_chain_pem: String,
    pub(super) private_key_bytes: Vec<u8>,
}

impl FetchedCertMaterial {
    /// Access the raw decoded private key bytes (e.g., PKCS#8 DER).
    pub fn private_key_bytes(&self) -> &[u8] {
        &self.private_key_bytes
    }

    /// Consume and return the raw decoded private key bytes.
    pub fn into_private_key_bytes(self) -> Vec<u8> {
        self.private_key_bytes
    }
}

impl fmt::Debug for FetchedCertMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchedCertMaterial")
            .field("hostname", &self.hostname)
            .field("tenant_id", &self.tenant_id)
            .field("cert_id", &self.cert_id)
            .field("cert_chain_pem_len", &self.cert_chain_pem.len())
            .field(
                "private_key",
                &format!("[REDACTED; {} bytes]", self.private_key_bytes.len()),
            )
            .finish()
    }
}

/// HTTP/1.1 client for `POST /v1/internal/ingress/certs/fetch`.
pub struct HttpCertFetchClient {
    config: ApiClientConfig,
    client: HttpApiClient,
}

impl HttpCertFetchClient {
    pub fn new(config: ApiClientConfig) -> Self {
        let client = HttpApiClient::new(config.clone());
        Self { config, client }
    }

    /// Fetch certificate chain PEM and private key material for `(hostname, tenant_id, cert_id)`.
    pub fn fetch_cert(
        &self,
        hostname: &str,
        tenant_id: TenantId,
        cert_id: u64,
    ) -> Result<FetchedCertMaterial, ApiClientError> {
        let normalized_host = normalize_cache_key(hostname)
            .ok_or_else(|| ApiClientError::InvalidInput("empty hostname".into()))?;
        let mut obj = BTreeMap::new();
        obj.insert(
            "hostname".to_owned(),
            json::JsonValue::String(normalized_host.clone()),
        );
        obj.insert(
            "tenant_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(tenant_id)),
        );
        obj.insert(
            "cert_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(cert_id)),
        );
        let body = json::JsonValue::Object(obj).to_json_string();
        let token = self
            .config
            .signer_token
            .as_deref()
            .or(self.config.bearer_token.as_deref());

        let resp = self.client.request(
            "POST",
            "/v1/internal/ingress/certs/fetch",
            Some(body.as_bytes()),
            token,
            self.config.io_timeout,
        )?;

        if resp.status != 200 {
            let (code, stamp) = parse_error_envelope(&resp.body)?;
            return Err(api_error(resp.status, code, stamp));
        }

        let val = json::parse_bytes(&resp.body)?;
        let map = val.as_object().ok_or_else(|| {
            ApiClientError::InvalidResponse("cert fetch response is not a JSON object".into())
        })?;
        let cert_chain_pem = required_str(map, "cert_chain_pem")?.to_owned();
        if cert_chain_pem.is_empty() {
            return Err(ApiClientError::InvalidResponse(
                "cert fetch `cert_chain_pem` is empty".into(),
            ));
        }
        let priv_b64 = required_str(map, "private_key_b64")?;
        let private_key_bytes = base64_decode(priv_b64)?;
        if private_key_bytes.is_empty() {
            return Err(ApiClientError::InvalidResponse(
                "cert fetch `private_key_b64` decoded empty".into(),
            ));
        }

        let resp_hostname = optional_str(map, "hostname")?
            .and_then(normalize_cache_key)
            .unwrap_or(normalized_host);
        let resp_tenant_id = optional_u64(map, "tenant_id")?.unwrap_or(tenant_id);
        let resp_cert_id = optional_u64(map, "cert_id")?.unwrap_or(cert_id);

        Ok(FetchedCertMaterial {
            hostname: resp_hostname,
            tenant_id: resp_tenant_id,
            cert_id: resp_cert_id,
            cert_chain_pem,
            private_key_bytes,
        })
    }
}
