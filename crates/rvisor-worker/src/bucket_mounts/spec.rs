//! Cloud bucket mount specification, validation, redacted credential resolution, and
//! [`BucketMountGrant`] construction.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::RwLock;

use rvisor_blob::{BucketMountGrant, BucketUri, S3Credentials};

/// Maximum allowed byte length for a guest mount path (`PATH_MAX`).
pub const MAX_MOUNT_PATH_BYTES: usize = 4096;

/// Maximum allowed byte length for a tenant secret name.
pub const MAX_SECRET_NAME_LEN: usize = 128;

/// Error returned while validating a [`CloudBucketMountSpec`] or resolving tenant credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BucketMountError {
    /// Guest mount path is empty, relative, root (`/`), too long, or contains traversal/NUL.
    InvalidMountPath(String),
    /// Two mount specs target the same normalized guest mount path.
    DuplicateMountPath(String),
    /// Bucket URI is malformed or uses an unsupported scheme (expected `s3://`, `r2://`, `gs://`).
    InvalidUri(String),
    /// Other mount configuration error (invalid secret name, endpoint, region, or object limit).
    InvalidConfig(String),
    /// Requested tenant secret was not found (fail-closed).
    SecretNotFound {
        /// Owning tenant identifier.
        tenant_id: u64,
        /// Referenced secret name.
        secret_name: String,
    },
    /// Backend error resolving tenant credentials (message never contains key material).
    CredentialResolution(String),
}

impl fmt::Display for BucketMountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidMountPath(msg) => write!(f, "invalid bucket mount path: {msg}"),
            Self::DuplicateMountPath(path) => {
                write!(f, "duplicate bucket mount path: {path:?}")
            }
            Self::InvalidUri(msg) => write!(f, "invalid bucket URI: {msg}"),
            Self::InvalidConfig(msg) => write!(f, "invalid bucket mount configuration: {msg}"),
            Self::SecretNotFound {
                tenant_id,
                secret_name,
            } => write!(
                f,
                "bucket credential secret {secret_name:?} not found for tenant {tenant_id}"
            ),
            Self::CredentialResolution(msg) => {
                write!(f, "bucket credential resolution failed: {msg}")
            }
        }
    }
}

impl std::error::Error for BucketMountError {}

/// Declarative worker-side specification for mounting an external S3, R2, or GCS bucket prefix
/// into a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloudBucketMountSpec {
    /// Absolute guest mount path (e.g. `"/data"`). Must start with `'/'`, not be `"/"`,
    /// contain no `..`, no NUL, and be at most [`MAX_MOUNT_PATH_BYTES`] bytes.
    pub mount_path: String,
    /// Cloud bucket URI (`s3://<bucket>[/<prefix>]`, `r2://...`, or `gs://...`).
    pub uri: String,
    /// When `true` (V1 default), write/delete operations against this mount are denied.
    /// When `false` (V2 RW), close/fsync commits are authorized.
    pub read_only: bool,
    /// Optional tenant secret name referencing S3/R2/GCS credentials held outside the guest.
    /// When `None`, the bucket is accessed anonymously (public bucket).
    pub secret_name: Option<String>,
    /// Optional explicit S3-compatible HTTP/HTTPS endpoint URL (e.g. R2
    /// `https://<account>.r2.cloudflarestorage.com` or local mock S3 / MinIO).
    pub endpoint: Option<String>,
    /// Optional SigV4 signing region (defaults per provider via [`BucketUri::default_region`]).
    pub region: Option<String>,
    /// Optional per-object byte cap enforced on guest reads/writes.
    pub max_object_bytes: Option<u64>,
}

impl CloudBucketMountSpec {
    /// Construct a read-only [`CloudBucketMountSpec`] for `mount_path` and `uri`.
    pub fn new(mount_path: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            mount_path: mount_path.into(),
            uri: uri.into(),
            read_only: true,
            secret_name: None,
            endpoint: None,
            region: None,
            max_object_bytes: None,
        }
    }

    /// Set whether the mount is read-only (`true`) or read-write (`false`).
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Attach a tenant secret name resolved out-of-guest for request signing.
    pub fn with_secret_name(mut self, secret_name: impl Into<String>) -> Self {
        self.secret_name = Some(secret_name.into());
        self
    }

    /// Set an explicit S3-compatible endpoint URL.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Set an explicit SigV4 signing region.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Set an optional maximum object size cap in bytes.
    pub fn with_max_object_bytes(mut self, max_object_bytes: u64) -> Self {
        self.max_object_bytes = Some(max_object_bytes);
        self
    }

    /// Validate all fields and return the normalized `(mount_path, BucketUri)`.
    pub fn validate(&self) -> Result<(String, BucketUri), BucketMountError> {
        let normalized_path = validate_mount_path(&self.mount_path)?;
        let parsed_uri = BucketUri::parse(&self.uri)
            .map_err(|err| BucketMountError::InvalidUri(err.to_string()))?;

        if let Some(ref secret_name) = self.secret_name {
            validate_secret_name(secret_name)?;
        }
        if let Some(0) = self.max_object_bytes {
            return Err(BucketMountError::InvalidConfig(
                "max_object_bytes must be greater than zero".to_owned(),
            ));
        }

        Ok((normalized_path, parsed_uri))
    }
}

/// Validate and normalize an absolute guest mount path.
///
/// Rejects empty paths, relative paths, `"/"`, paths exceeding [`MAX_MOUNT_PATH_BYTES`],
/// NUL/control characters, backslashes, empty segments (`"//"`), and `"."` / `".."` segments.
pub fn validate_mount_path(path: &str) -> Result<String, BucketMountError> {
    if path.is_empty() {
        return Err(BucketMountError::InvalidMountPath(
            "mount path must not be empty".to_owned(),
        ));
    }
    if path.len() > MAX_MOUNT_PATH_BYTES {
        return Err(BucketMountError::InvalidMountPath(format!(
            "mount path length {} exceeds maximum {MAX_MOUNT_PATH_BYTES} bytes",
            path.len()
        )));
    }
    if !path.starts_with('/') {
        return Err(BucketMountError::InvalidMountPath(format!(
            "mount path {path:?} must be absolute (start with '/')"
        )));
    }
    if path.contains('\0') || path.contains('\\') || path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(BucketMountError::InvalidMountPath(format!(
            "mount path {path:?} contains forbidden NUL, backslash, or control character"
        )));
    }

    // Reject raw `"/"` and any trailing duplicate slashes such as `"/data//"`.
    if path == "/" {
        return Err(BucketMountError::InvalidMountPath(
            "mount path must not be root '/'".to_owned(),
        ));
    }
    if path.ends_with("//") {
        return Err(BucketMountError::InvalidMountPath(format!(
            "mount path {path:?} contains empty path segment"
        )));
    }
    let normalized = path.strip_suffix('/').unwrap_or(path);
    if normalized.is_empty() {
        return Err(BucketMountError::InvalidMountPath(
            "mount path must not be root '/'".to_owned(),
        ));
    }
    for seg in normalized[1..].split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(BucketMountError::InvalidMountPath(format!(
                "mount path {path:?} contains forbidden segment {seg:?}"
            )));
        }
    }

    Ok(normalized.to_owned())
}

fn validate_secret_name(name: &str) -> Result<(), BucketMountError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_SECRET_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b));
    if !ok {
        return Err(BucketMountError::InvalidConfig(format!(
            "invalid secret_name {name:?}: expected 1..={MAX_SECRET_NAME_LEN} of [A-Za-z0-9._:/-]"
        )));
    }
    Ok(())
}

/// Out-of-guest cloud bucket credentials resolved for a tenant secret.
///
/// [`fmt::Debug`] always redacts all key and token fields so credentials never leak into logs,
/// traces, or error messages.
#[derive(Clone, Eq, PartialEq)]
pub struct CloudBucketCredentials {
    /// AWS / R2 / GCS HMAC access key identifier.
    pub access_key_id: String,
    /// AWS / R2 / GCS HMAC secret access key.
    pub secret_access_key: String,
    /// Optional temporary session token (`x-amz-security-token`).
    pub session_token: Option<String>,
}

impl CloudBucketCredentials {
    /// Construct static access-key credentials without a session token.
    pub fn new(access_key_id: impl Into<String>, secret_access_key: impl Into<String>) -> Self {
        Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: None,
        }
    }

    /// Attach a temporary STS session token.
    pub fn with_session_token(mut self, token: impl Into<String>) -> Self {
        self.session_token = Some(token.into());
        self
    }

    /// Convert into [`S3Credentials`] for SigV4 request signing in `rvisor-worker-pager`.
    pub fn to_s3_credentials(&self) -> S3Credentials {
        let creds = S3Credentials::new(self.access_key_id.clone(), self.secret_access_key.clone());
        match &self.session_token {
            Some(tok) => creds.with_session_token(tok.clone()),
            None => creds,
        }
    }
}

impl fmt::Debug for CloudBucketCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudBucketCredentials")
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Out-of-guest resolver that maps `(tenant_id, secret_name)` to [`CloudBucketCredentials`].
pub trait BucketCredentialResolver: Send + Sync {
    /// Resolve `secret_name` owned by `tenant_id`. Implementations must fail closed with
    /// [`BucketMountError::SecretNotFound`] when the secret does not exist for `tenant_id`.
    fn resolve(
        &self,
        tenant_id: u64,
        secret_name: &str,
    ) -> Result<CloudBucketCredentials, BucketMountError>;
}

/// In-memory [`BucketCredentialResolver`] for tests and local development.
///
/// [`fmt::Debug`] reports only the number of registered entries and never prints credentials.
#[derive(Default)]
pub struct StaticBucketCredentialResolver {
    entries: RwLock<HashMap<(u64, String), CloudBucketCredentials>>,
}

impl fmt::Debug for StaticBucketCredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().unwrap_or_else(|e| e.into_inner()).len();
        f.debug_struct("StaticBucketCredentialResolver")
            .field("entry_count", &count)
            .finish()
    }
}

impl StaticBucketCredentialResolver {
    /// Construct an empty [`StaticBucketCredentialResolver`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert (or replace) credentials for `(tenant_id, secret_name)`.
    pub fn insert(
        &self,
        tenant_id: u64,
        secret_name: impl Into<String>,
        credentials: CloudBucketCredentials,
    ) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert((tenant_id, secret_name.into()), credentials);
    }

    /// Builder-style helper inserting credentials for `(tenant_id, secret_name)`.
    pub fn with_credentials(
        self,
        tenant_id: u64,
        secret_name: impl Into<String>,
        credentials: CloudBucketCredentials,
    ) -> Self {
        self.insert(tenant_id, secret_name, credentials);
        self
    }
}

impl BucketCredentialResolver for StaticBucketCredentialResolver {
    fn resolve(
        &self,
        tenant_id: u64,
        secret_name: &str,
    ) -> Result<CloudBucketCredentials, BucketMountError> {
        self.entries
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(tenant_id, secret_name.to_owned()))
            .cloned()
            .ok_or_else(|| BucketMountError::SecretNotFound {
                tenant_id,
                secret_name: secret_name.to_owned(),
            })
    }
}

/// Validate `spec`, resolve tenant credentials outside the guest (when `secret_name` is set),
/// and build a worker-ready [`BucketMountGrant`] with the given `grant_id`.
pub fn resolve_bucket_grant(
    tenant_id: u64,
    grant_id: u32,
    spec: &CloudBucketMountSpec,
    resolver: &dyn BucketCredentialResolver,
) -> Result<BucketMountGrant, BucketMountError> {
    if grant_id == 0 {
        return Err(BucketMountError::InvalidConfig(
            "grant_id must be non-zero".to_owned(),
        ));
    }
    let (_, parsed_uri) = spec.validate()?;

    let credentials = match &spec.secret_name {
        Some(secret_name) => {
            let resolved = resolver.resolve(tenant_id, secret_name)?;
            if resolved.access_key_id.is_empty() || resolved.secret_access_key.is_empty() {
                return Err(BucketMountError::CredentialResolution(format!(
                    "secret {secret_name:?} resolved to empty access or secret key"
                )));
            }
            resolved.to_s3_credentials()
        }
        None => S3Credentials::new("", ""),
    };

    parsed_uri
        .into_grant(
            tenant_id,
            grant_id,
            spec.endpoint.as_deref(),
            spec.region.as_deref(),
            None,
            credentials,
            spec.read_only,
        )
        .map_err(|err| BucketMountError::InvalidConfig(err.to_string()))
}

/// Validate a slice of [`CloudBucketMountSpec`]s (rejecting duplicate normalized mount paths),
/// resolve each spec's out-of-guest credentials, and return sequentially numbered
/// [`BucketMountGrant`]s (`grant_id` starting at `1`).
pub fn resolve_bucket_grants(
    tenant_id: u64,
    specs: &[CloudBucketMountSpec],
    resolver: &dyn BucketCredentialResolver,
) -> Result<Vec<BucketMountGrant>, BucketMountError> {
    let mut seen_paths = BTreeSet::new();
    let mut grants = Vec::with_capacity(specs.len());

    for (idx, spec) in specs.iter().enumerate() {
        let normalized_path = validate_mount_path(&spec.mount_path)?;
        if !seen_paths.insert(normalized_path.clone()) {
            return Err(BucketMountError::DuplicateMountPath(normalized_path));
        }
        let grant_id = u32::try_from(idx + 1).map_err(|_| {
            BucketMountError::InvalidConfig(
                "too many bucket mounts for a single sandbox".to_owned(),
            )
        })?;
        grants.push(resolve_bucket_grant(tenant_id, grant_id, spec, resolver)?);
    }

    Ok(grants)
}
