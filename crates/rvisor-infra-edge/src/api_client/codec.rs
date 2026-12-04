use super::types::ApiClientError;

/// Encode `input` into standard RFC 4648 padded Base64.
pub fn base64_encode(input: &[u8]) -> String {
    rvisor_common::base64::encode_std(input)
}

/// Strictly decode standard RFC 4648 padded Base64.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, ApiClientError> {
    rvisor_common::base64::decode_std(input)
        .map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
}

pub(crate) mod json {
    pub(crate) use rvisor_common::json::{Map, Value, to_string};

    use super::ApiClientError;

    const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Result<Value, ApiClientError> {
        rvisor_common::json::parse_slice(bytes, MAX_JSON_BYTES)
            .map_err(|e| ApiClientError::InvalidResponse(e.to_string()))
    }
}
