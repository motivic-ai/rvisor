use std::fmt;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::secrets::validate_secret_name;

/// Cloud object storage provider (`s3`, `r2`, or `gcs`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BucketProvider {
    S3,
    R2,
    Gcs,
}

impl BucketProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::S3 => "s3",
            Self::R2 => "r2",
            Self::Gcs => "gcs",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "s3" => Ok(Self::S3),
            "r2" => Ok(Self::R2),
            "gcs" => Ok(Self::Gcs),
            other => Err(Error::InvalidInput(format!(
                "invalid bucket provider `{other}` (expected `s3`, `r2`, or `gcs`)"
            ))),
        }
    }
}

impl fmt::Display for BucketProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Access mode for a mounted cloud bucket (`ro` or `rw`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BucketMountMode {
    Ro,
    Rw,
}

impl BucketMountMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ro => "ro",
            Self::Rw => "rw",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "ro" => Ok(Self::Ro),
            "rw" => Ok(Self::Rw),
            other => Err(Error::InvalidInput(format!(
                "invalid bucket mount mode `{other}` (expected `ro` or `rw`)"
            ))),
        }
    }
}

impl fmt::Display for BucketMountMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// S3 / R2 / GCS bucket mount attached to `CreateSandboxRequest`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloudBucketMount {
    pub provider: BucketProvider,
    pub bucket: String,
    pub prefix: Option<String>,
    pub mount_path: String,
    pub mode: Option<BucketMountMode>,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub credentials_secret: Option<String>,
}

impl CloudBucketMount {
    pub fn new(
        provider: BucketProvider,
        bucket: impl Into<String>,
        mount_path: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            bucket: bucket.into(),
            prefix: None,
            mount_path: mount_path.into(),
            mode: None,
            endpoint: None,
            region: None,
            credentials_secret: None,
        }
    }

    pub fn s3(bucket: impl Into<String>, mount_path: impl Into<String>) -> Self {
        Self::new(BucketProvider::S3, bucket, mount_path)
    }

    pub fn r2(bucket: impl Into<String>, mount_path: impl Into<String>) -> Self {
        Self::new(BucketProvider::R2, bucket, mount_path)
    }

    pub fn gcs(bucket: impl Into<String>, mount_path: impl Into<String>) -> Self {
        Self::new(BucketProvider::Gcs, bucket, mount_path)
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    pub fn with_mode(mut self, mode: BucketMountMode) -> Self {
        self.mode = Some(mode);
        self
    }

    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    pub fn with_credentials_secret(mut self, secret_name: impl Into<String>) -> Self {
        self.credentials_secret = Some(secret_name.into());
        self
    }

    pub fn validate(&self) -> Result<()> {
        let bucket = self.bucket.trim();
        if bucket.is_empty() || self.bucket.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(Error::InvalidInput(format!(
                "invalid bucket name `{}`: must be non-empty without whitespace or control characters",
                self.bucket
            )));
        }
        if !self.mount_path.starts_with('/') {
            return Err(Error::InvalidInput(format!(
                "bucket mount_path `{}` must be an absolute path starting with `/`",
                self.mount_path
            )));
        }
        if self
            .mount_path
            .bytes()
            .any(|b| b == 0 || b == b'\r' || b == b'\n')
        {
            return Err(Error::InvalidInput(
                "bucket mount_path must not contain NUL or newline characters".into(),
            ));
        }
        if self.mount_path.split('/').any(|seg| seg == "..") {
            return Err(Error::InvalidInput(format!(
                "bucket mount_path `{}` must not contain `..` path segments",
                self.mount_path
            )));
        }
        if let Some(ref prefix) = self.prefix
            && prefix.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
        {
            return Err(Error::InvalidInput(
                "bucket prefix must not contain NUL or newline characters".into(),
            ));
        }
        if let Some(ref endpoint) = self.endpoint {
            validate_non_empty_trimmed(endpoint, "endpoint")?;
        }
        if let Some(ref region) = self.region {
            validate_non_empty_trimmed(region, "region")?;
        }
        if let Some(ref secret) = self.credentials_secret {
            validate_non_empty_trimmed(secret, "credentials_secret")?;
            validate_secret_name(secret.trim())?;
        }
        Ok(())
    }

    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = JsonObject::new();
        obj.insert("provider".into(), JsonValue::from(self.provider.as_str()));
        obj.insert("bucket".into(), JsonValue::from(self.bucket.as_str()));
        if let Some(ref prefix) = self.prefix {
            obj.insert("prefix".into(), JsonValue::from(prefix.as_str()));
        }
        obj.insert(
            "mount_path".into(),
            JsonValue::from(self.mount_path.as_str()),
        );
        if let Some(mode) = self.mode {
            obj.insert("mode".into(), JsonValue::from(mode.as_str()));
        }
        if let Some(ref endpoint) = self.endpoint {
            obj.insert("endpoint".into(), JsonValue::from(endpoint.trim()));
        }
        if let Some(ref region) = self.region {
            obj.insert("region".into(), JsonValue::from(region.trim()));
        }
        if let Some(ref secret) = self.credentials_secret {
            obj.insert("credentials_secret".into(), JsonValue::from(secret.trim()));
        }
        Ok(JsonValue::Object(obj))
    }

    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for CloudBucketMount".into()))?;
        let provider_str = obj
            .get("provider")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `provider` in CloudBucketMount".into()))?;
        let provider =
            BucketProvider::parse(provider_str).map_err(|e| Error::Protocol(e.to_string()))?;
        let bucket = obj
            .get("bucket")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `bucket` in CloudBucketMount".into()))?
            .to_owned();
        let prefix = obj
            .get("prefix")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let mount_path = obj
            .get("mount_path")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `mount_path` in CloudBucketMount".into()))?
            .to_owned();
        let mode = match obj.get("mode") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                Some(BucketMountMode::parse(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `mode` in CloudBucketMount: expected string".into(),
                ));
            }
        };
        let endpoint = obj
            .get("endpoint")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let region = obj
            .get("region")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let credentials_secret = obj
            .get("credentials_secret")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            provider,
            bucket,
            prefix,
            mount_path,
            mode,
            endpoint,
            region,
            credentials_secret,
        })
    }
}

fn validate_non_empty_trimmed(val: &str, field: &str) -> Result<()> {
    if val.trim().is_empty() || val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(Error::InvalidInput(format!(
            "bucket `{field}` must be non-empty and must not contain control characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
