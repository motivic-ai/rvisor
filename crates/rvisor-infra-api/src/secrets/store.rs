//! Secret store backend trait, in-memory reference store, and `rvisor-infra-data`
//! encrypted-`Dict` (`OBJ_FLAG_ENCRYPTED`) store.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, OBJ_FLAG_ENCRYPTED, ObjectKind, SecretMountMode, SecretRecord,
};
use rvisor_infra_svid::{
    SEALED_SCOPE_BODY, SEALED_SCOPE_HEADERS, SEALED_SECRETS_KEY_LEN, SealedEgressSecret,
    SpawnSecretsAad, SpawnSecretsBundle, seal_spawn_secrets,
};
use rvisor_protocol::{Attempt, JobId, PlacementEpoch, ProjectId};

use super::model::{
    CreateOrUpdateSecretRequest, ResolvedSecretEntry, SecretMetadata, generate_secret_id,
    validate_secret_name,
};

/// Default maximum number of secrets permitted per tenant.
pub const DEFAULT_MAX_SECRETS_PER_TENANT: usize = 256;

/// Default `rvisor-infra-data` namespace for control-plane encrypted secrets dicts.
pub const DEFAULT_SECRETS_NAMESPACE: &str = "rvisor.control";

/// Default `rvisor-infra-data` encrypted dict name for tenant secrets.
pub const DEFAULT_SECRETS_DICT: &str = "rvisor.secrets";

const DATA_SCAN_PAGE_LIMIT: u32 = 256;
const DATA_GET_BATCH_SIZE: usize = 64;

/// Canonical tenant prefix inside the shared encrypted `Dict`: `"t:<tenant_id>:s:"`.
pub fn secret_tenant_prefix(tenant_id: ProjectId) -> String {
    format!("t:{tenant_id}:s:")
}

/// Canonical entry key inside the shared encrypted `Dict`: `"t:<tenant_id>:s:<name>"`.
pub fn secret_dict_key(tenant_id: ProjectId, name: &str) -> String {
    format!("t:{tenant_id}:s:{name}")
}

/// Errors returned by [`SecretStoreBackend`] implementations.
///
/// Error messages never include raw secret values.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecretStoreError {
    InvalidArgument(String),
    AlreadyExists(String),
    NotFound(String),
    LimitExceeded(String),
    Backend(String),
}

impl fmt::Display for SecretStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(msg)
            | Self::AlreadyExists(msg)
            | Self::NotFound(msg)
            | Self::LimitExceeded(msg)
            | Self::Backend(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SecretStoreError {}

/// Pluggable storage backend for tenant-scoped secrets.
pub trait SecretStoreBackend: Send + Sync {
    /// Create a new secret for `tenant_id`, failing with [`SecretStoreError::AlreadyExists`] if
    /// `req.name` already exists for this tenant.
    fn create(
        &self,
        tenant_id: ProjectId,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<SecretMetadata, SecretStoreError>;

    /// Create or update `name` for `tenant_id`, returning `(metadata, created)`.
    ///
    /// On update, preserves `id` and `created_at_unix_ms` and increments `version`.
    fn upsert(
        &self,
        tenant_id: ProjectId,
        name: &str,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<(SecretMetadata, bool), SecretStoreError>;

    /// Fetch public metadata for `(tenant_id, name)` without exposing the secret value.
    fn get_metadata(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<Option<SecretMetadata>, SecretStoreError>;

    /// List public metadata for all secrets owned by `tenant_id`, sorted by name.
    fn list_metadata(&self, tenant_id: ProjectId) -> Result<Vec<SecretMetadata>, SecretStoreError>;

    /// Delete `(tenant_id, name)`, returning `true` if a secret existed and was removed.
    fn delete(&self, tenant_id: ProjectId, name: &str) -> Result<bool, SecretStoreError>;

    /// Resolve decrypted secret entries strictly for `tenant_id`.
    ///
    /// Fails with [`SecretStoreError::NotFound`] if any requested name does not exist for
    /// `tenant_id`.
    fn resolve_for_worker(
        &self,
        tenant_id: ProjectId,
        names: &[String],
    ) -> Result<Vec<ResolvedSecretEntry>, SecretStoreError>;
}

/// Thread-safe, cheaply cloneable handle wrapping any [`SecretStoreBackend`].
#[derive(Clone)]
pub struct SecretStoreHandle {
    backend: Arc<dyn SecretStoreBackend>,
}

impl SecretStoreHandle {
    /// Wrap a concrete [`SecretStoreBackend`] implementation.
    pub fn new<B: SecretStoreBackend + 'static>(backend: B) -> Self {
        Self {
            backend: Arc::new(backend),
        }
    }

    /// Wrap an already-allocated `Arc<dyn SecretStoreBackend>`.
    pub fn from_arc(backend: Arc<dyn SecretStoreBackend>) -> Self {
        Self { backend }
    }

    /// Construct a default in-memory secret store handle.
    pub fn in_memory() -> Self {
        Self::new(InMemorySecretStore::new())
    }

    pub fn create(
        &self,
        tenant_id: ProjectId,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<SecretMetadata, SecretStoreError> {
        self.backend.create(tenant_id, req, now_ms)
    }

    pub fn upsert(
        &self,
        tenant_id: ProjectId,
        name: &str,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<(SecretMetadata, bool), SecretStoreError> {
        self.backend.upsert(tenant_id, name, req, now_ms)
    }

    pub fn get_metadata(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<Option<SecretMetadata>, SecretStoreError> {
        self.backend.get_metadata(tenant_id, name)
    }

    pub fn list_metadata(
        &self,
        tenant_id: ProjectId,
    ) -> Result<Vec<SecretMetadata>, SecretStoreError> {
        self.backend.list_metadata(tenant_id)
    }

    pub fn delete(&self, tenant_id: ProjectId, name: &str) -> Result<bool, SecretStoreError> {
        self.backend.delete(tenant_id, name)
    }

    pub fn resolve_for_worker(
        &self,
        tenant_id: ProjectId,
        names: &[String],
    ) -> Result<Vec<ResolvedSecretEntry>, SecretStoreError> {
        self.backend.resolve_for_worker(tenant_id, names)
    }

    /// Resolve tenant-scoped secret `names` and AEAD-seal them into an Option B
    /// `SpawnItem::sealed_secrets` payload bound to `(job_id, tenant_id, attempt, epoch)`.
    ///
    /// Option B zero-tax invariant: when `names` is empty, returns `Ok(Vec::new())`
    /// without touching the backend.
    pub fn seal_secrets_for_spawn(
        &self,
        seal_key: &[u8; SEALED_SECRETS_KEY_LEN],
        job_id: JobId,
        tenant_id: ProjectId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        names: &[String],
    ) -> Result<Vec<u8>, SecretStoreError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let resolved = self.resolve_for_worker(tenant_id, names)?;
        let mut bundle = SpawnSecretsBundle::default();
        for entry in &resolved {
            match entry.mode {
                SecretMountMode::Env => {
                    bundle
                        .env_secrets
                        .push((entry.name.clone(), entry.value.clone()));
                }
                SecretMountMode::Egress => {
                    let mut scope = 0u8;
                    if entry.inject_headers {
                        scope |= SEALED_SCOPE_HEADERS;
                    }
                    if entry.inject_body {
                        scope |= SEALED_SCOPE_BODY;
                    }
                    bundle.egress_secrets.push(SealedEgressSecret {
                        env_name: entry.name.clone(),
                        value: entry.value.clone(),
                        allow_hosts: entry.allow_hosts.clone(),
                        scope,
                    });
                }
            }
        }
        let aad = SpawnSecretsAad {
            job_id,
            tenant_id,
            attempt,
            epoch,
        };
        seal_spawn_secrets(seal_key, &aad, &bundle)
            .map_err(|e| SecretStoreError::InvalidArgument(e.to_string()))
    }
}

impl Default for SecretStoreHandle {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl fmt::Debug for SecretStoreHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretStoreHandle").finish_non_exhaustive()
    }
}

fn decode_checked_record(
    tenant_id: ProjectId,
    expected_name: Option<&str>,
    bytes: &[u8],
) -> Result<SecretRecord, SecretStoreError> {
    let rec = SecretRecord::decode(bytes)
        .map_err(|e| SecretStoreError::Backend(format!("corrupt secret record: {e}")))?;
    if rec.tenant_id != tenant_id {
        return Err(SecretStoreError::Backend(
            "stored secret record tenant_id mismatch".to_owned(),
        ));
    }
    if let Some(name) = expected_name
        && rec.name != name
    {
        return Err(SecretStoreError::Backend(
            "stored secret record name mismatch".to_owned(),
        ));
    }
    Ok(rec)
}

fn prepare_upsert_request(
    name: &str,
    req: &CreateOrUpdateSecretRequest,
) -> Result<CreateOrUpdateSecretRequest, SecretStoreError> {
    validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
    if !req.name.is_empty() && req.name != name {
        return Err(SecretStoreError::InvalidArgument(format!(
            "request body name `{}` does not match path name `{name}`",
            req.name
        )));
    }
    let mut normalized = req.clone();
    normalized.name = name.to_owned();
    Ok(normalized)
}

/// Thread-safe in-memory [`SecretStoreBackend`] storing canonical `RVSR`-encoded bytes under
/// `(tenant_id, name)` so dev/test paths exercise the exact wire codec and validation.
pub struct InMemorySecretStore {
    entries: RwLock<BTreeMap<(ProjectId, String), Vec<u8>>>,
    max_secrets_per_tenant: usize,
}

impl InMemorySecretStore {
    /// Construct an empty in-memory store with [`DEFAULT_MAX_SECRETS_PER_TENANT`].
    pub fn new() -> Self {
        Self::with_max_per_tenant(DEFAULT_MAX_SECRETS_PER_TENANT)
    }

    /// Construct an empty in-memory store with a custom per-tenant secret cap.
    pub fn with_max_per_tenant(max_secrets_per_tenant: usize) -> Self {
        Self {
            entries: RwLock::new(BTreeMap::new()),
            max_secrets_per_tenant,
        }
    }
}

impl Default for InMemorySecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for InMemorySecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().unwrap_or_else(|e| e.into_inner()).len();
        f.debug_struct("InMemorySecretStore")
            .field("entry_count", &count)
            .field("max_secrets_per_tenant", &self.max_secrets_per_tenant)
            .finish()
    }
}

impl SecretStoreBackend for InMemorySecretStore {
    fn create(
        &self,
        tenant_id: ProjectId,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<SecretMetadata, SecretStoreError> {
        let secret_id = generate_secret_id().map_err(SecretStoreError::Backend)?;
        let record = req
            .to_record(secret_id, tenant_id, 1, now_ms, now_ms)
            .map_err(SecretStoreError::InvalidArgument)?;
        let encoded = record
            .encode()
            .map_err(|e| SecretStoreError::Backend(format!("encode secret record: {e}")))?;

        let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, record.name.clone());
        if map.contains_key(&key) {
            return Err(SecretStoreError::AlreadyExists(format!(
                "secret `{}` already exists",
                record.name
            )));
        }
        let tenant_count = map
            .range((tenant_id, String::new())..)
            .take_while(|((tid, _), _)| *tid == tenant_id)
            .count();
        if tenant_count >= self.max_secrets_per_tenant {
            return Err(SecretStoreError::LimitExceeded(format!(
                "tenant secret limit ({}) reached",
                self.max_secrets_per_tenant
            )));
        }

        let meta = SecretMetadata::from_record(&record);
        map.insert(key, encoded);
        Ok(meta)
    }

    fn upsert(
        &self,
        tenant_id: ProjectId,
        name: &str,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<(SecretMetadata, bool), SecretStoreError> {
        let normalized = prepare_upsert_request(name, req)?;
        let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, normalized.name.clone());

        if let Some(existing_bytes) = map.get(&key) {
            let existing = decode_checked_record(tenant_id, Some(name), existing_bytes)?;
            let next_version = existing.version.saturating_add(1);
            let updated = normalized
                .to_record(
                    existing.secret_id.clone(),
                    tenant_id,
                    next_version,
                    existing.created_at_unix_ms,
                    now_ms,
                )
                .map_err(SecretStoreError::InvalidArgument)?;
            let encoded = updated
                .encode()
                .map_err(|e| SecretStoreError::Backend(format!("encode secret record: {e}")))?;
            let meta = SecretMetadata::from_record(&updated);
            map.insert(key, encoded);
            Ok((meta, false))
        } else {
            let tenant_count = map
                .range((tenant_id, String::new())..)
                .take_while(|((tid, _), _)| *tid == tenant_id)
                .count();
            if tenant_count >= self.max_secrets_per_tenant {
                return Err(SecretStoreError::LimitExceeded(format!(
                    "tenant secret limit ({}) reached",
                    self.max_secrets_per_tenant
                )));
            }
            let secret_id = generate_secret_id().map_err(SecretStoreError::Backend)?;
            let created = normalized
                .to_record(secret_id, tenant_id, 1, now_ms, now_ms)
                .map_err(SecretStoreError::InvalidArgument)?;
            let encoded = created
                .encode()
                .map_err(|e| SecretStoreError::Backend(format!("encode secret record: {e}")))?;
            let meta = SecretMetadata::from_record(&created);
            map.insert(key, encoded);
            Ok((meta, true))
        }
    }

    fn get_metadata(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<Option<SecretMetadata>, SecretStoreError> {
        validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
        let map = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let Some(bytes) = map.get(&(tenant_id, name.to_owned())) else {
            return Ok(None);
        };
        let rec = decode_checked_record(tenant_id, Some(name), bytes)?;
        Ok(Some(SecretMetadata::from_record(&rec)))
    }

    fn list_metadata(&self, tenant_id: ProjectId) -> Result<Vec<SecretMetadata>, SecretStoreError> {
        let map = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for ((_, name), bytes) in map
            .range((tenant_id, String::new())..)
            .take_while(|((tid, _), _)| *tid == tenant_id)
        {
            let rec = decode_checked_record(tenant_id, Some(name), bytes)?;
            out.push(SecretMetadata::from_record(&rec));
        }
        Ok(out)
    }

    fn delete(&self, tenant_id: ProjectId, name: &str) -> Result<bool, SecretStoreError> {
        validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
        let mut map = self.entries.write().unwrap_or_else(|e| e.into_inner());
        Ok(map.remove(&(tenant_id, name.to_owned())).is_some())
    }

    fn resolve_for_worker(
        &self,
        tenant_id: ProjectId,
        names: &[String],
    ) -> Result<Vec<ResolvedSecretEntry>, SecretStoreError> {
        let map = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let mut resolved = Vec::with_capacity(names.len());
        for name in names {
            validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
            let Some(bytes) = map.get(&(tenant_id, name.clone())) else {
                return Err(SecretStoreError::NotFound(format!(
                    "secret `{name}` not found"
                )));
            };
            let rec = decode_checked_record(tenant_id, Some(name), bytes)?;
            let entry =
                ResolvedSecretEntry::try_from_record(&rec).map_err(SecretStoreError::Backend)?;
            resolved.push(entry);
        }
        Ok(resolved)
    }
}

/// Durable [`SecretStoreBackend`] backed by an encrypted `rvisor-infra-data` `Dict`
/// (`OBJ_FLAG_ENCRYPTED`), storing canonical `RVSR` records under `t:<tenant_id>:s:<name>`.
pub struct DataClientSecretStore {
    client: Mutex<DataClient>,
    object_id: u64,
    max_secrets_per_tenant: usize,
}

impl DataClientSecretStore {
    /// Open or create the encrypted `Dict` (`OBJ_FLAG_ENCRYPTED`) named `dict_name` in
    /// [`DEFAULT_SECRETS_NAMESPACE`].
    pub fn open_or_create(client: DataClient, dict_name: &str) -> Result<Self, SecretStoreError> {
        Self::open_or_create_in_namespace(client, DEFAULT_SECRETS_NAMESPACE, dict_name)
    }

    /// Open or create the encrypted `Dict` (`OBJ_FLAG_ENCRYPTED`) named `dict_name` in
    /// `namespace`.
    pub fn open_or_create_in_namespace(
        mut client: DataClient,
        namespace: &str,
        dict_name: &str,
    ) -> Result<Self, SecretStoreError> {
        let mut req = CreateOrOpenReq::named(ObjectKind::Dict, namespace, dict_name);
        req.obj_flags = OBJ_FLAG_ENCRYPTED;
        req.durable_default = true;
        let resp = client
            .create_or_open(&req)
            .map_err(|e| SecretStoreError::Backend(format!("open encrypted secrets dict: {e}")))?;
        Ok(Self {
            client: Mutex::new(client),
            object_id: resp.object_id,
            max_secrets_per_tenant: DEFAULT_MAX_SECRETS_PER_TENANT,
        })
    }

    /// Override the maximum number of secrets allowed per tenant.
    pub fn with_max_per_tenant(mut self, max_secrets_per_tenant: usize) -> Self {
        self.max_secrets_per_tenant = max_secrets_per_tenant;
        self
    }

    /// Return the underlying encrypted `Dict` object ID.
    pub fn object_id(&self) -> u64 {
        self.object_id
    }

    fn scan_tenant_keys(
        client: &mut DataClient,
        object_id: u64,
        tenant_id: ProjectId,
    ) -> Result<Vec<Vec<u8>>, SecretStoreError> {
        let prefix = secret_tenant_prefix(tenant_id);
        let mut keys = Vec::new();
        let mut after_key: Option<Vec<u8>> = None;
        loop {
            let scan = client
                .dict_scan(
                    object_id,
                    prefix.as_bytes(),
                    after_key.as_deref(),
                    DATA_SCAN_PAGE_LIMIT,
                    0,
                    false,
                )
                .map_err(|e| SecretStoreError::Backend(format!("dict_scan secrets: {e}")))?;
            for entry in scan.entries {
                after_key = Some(entry.key.clone());
                keys.push(entry.key);
            }
            if scan.done {
                break;
            }
        }
        Ok(keys)
    }
}

impl fmt::Debug for DataClientSecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataClientSecretStore")
            .field("object_id", &self.object_id)
            .field("max_secrets_per_tenant", &self.max_secrets_per_tenant)
            .finish()
    }
}

impl SecretStoreBackend for DataClientSecretStore {
    fn create(
        &self,
        tenant_id: ProjectId,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<SecretMetadata, SecretStoreError> {
        let secret_id = generate_secret_id().map_err(SecretStoreError::Backend)?;
        let record = req
            .to_record(secret_id, tenant_id, 1, now_ms, now_ms)
            .map_err(SecretStoreError::InvalidArgument)?;
        let encoded = record
            .encode()
            .map_err(|e| SecretStoreError::Backend(format!("encode secret record: {e}")))?;
        let key = secret_dict_key(tenant_id, &record.name);

        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let existing = client
            .dict_get(self.object_id, &[key.as_bytes()], false)
            .map_err(|e| SecretStoreError::Backend(format!("dict_get secret: {e}")))?;
        if existing.first().and_then(Option::as_ref).is_some() {
            return Err(SecretStoreError::AlreadyExists(format!(
                "secret `{}` already exists",
                record.name
            )));
        }

        let tenant_keys = Self::scan_tenant_keys(&mut client, self.object_id, tenant_id)?;
        if tenant_keys.len() >= self.max_secrets_per_tenant {
            return Err(SecretStoreError::LimitExceeded(format!(
                "tenant secret limit ({}) reached",
                self.max_secrets_per_tenant
            )));
        }

        let cas = client
            .dict_cas(self.object_id, key.as_bytes(), None, Some(&encoded), true)
            .map_err(|e| SecretStoreError::Backend(format!("dict_cas secret: {e}")))?;
        if !cas.swapped {
            return Err(SecretStoreError::AlreadyExists(format!(
                "secret `{}` already exists",
                record.name
            )));
        }
        Ok(SecretMetadata::from_record(&record))
    }

    fn upsert(
        &self,
        tenant_id: ProjectId,
        name: &str,
        req: &CreateOrUpdateSecretRequest,
        now_ms: u64,
    ) -> Result<(SecretMetadata, bool), SecretStoreError> {
        let normalized = prepare_upsert_request(name, req)?;
        let key = secret_dict_key(tenant_id, &normalized.name);

        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let got = client
            .dict_get(self.object_id, &[key.as_bytes()], false)
            .map_err(|e| SecretStoreError::Backend(format!("dict_get secret: {e}")))?;

        let (record, created) = if let Some(item) = got.into_iter().next().flatten() {
            let existing = decode_checked_record(tenant_id, Some(name), &item.value)?;
            let next_version = existing.version.saturating_add(1);
            let updated = normalized
                .to_record(
                    existing.secret_id.clone(),
                    tenant_id,
                    next_version,
                    existing.created_at_unix_ms,
                    now_ms,
                )
                .map_err(SecretStoreError::InvalidArgument)?;
            (updated, false)
        } else {
            let tenant_keys = Self::scan_tenant_keys(&mut client, self.object_id, tenant_id)?;
            if tenant_keys.len() >= self.max_secrets_per_tenant {
                return Err(SecretStoreError::LimitExceeded(format!(
                    "tenant secret limit ({}) reached",
                    self.max_secrets_per_tenant
                )));
            }
            let secret_id = generate_secret_id().map_err(SecretStoreError::Backend)?;
            let created_rec = normalized
                .to_record(secret_id, tenant_id, 1, now_ms, now_ms)
                .map_err(SecretStoreError::InvalidArgument)?;
            (created_rec, true)
        };

        let encoded = record
            .encode()
            .map_err(|e| SecretStoreError::Backend(format!("encode secret record: {e}")))?;
        client
            .dict_put(
                self.object_id,
                &[(key.as_bytes(), encoded.as_slice())],
                true,
            )
            .map_err(|e| SecretStoreError::Backend(format!("dict_put secret: {e}")))?;

        Ok((SecretMetadata::from_record(&record), created))
    }

    fn get_metadata(
        &self,
        tenant_id: ProjectId,
        name: &str,
    ) -> Result<Option<SecretMetadata>, SecretStoreError> {
        validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
        let key = secret_dict_key(tenant_id, name);
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let got = client
            .dict_get(self.object_id, &[key.as_bytes()], false)
            .map_err(|e| SecretStoreError::Backend(format!("dict_get secret: {e}")))?;
        let Some(item) = got.into_iter().next().flatten() else {
            return Ok(None);
        };
        let rec = decode_checked_record(tenant_id, Some(name), &item.value)?;
        Ok(Some(SecretMetadata::from_record(&rec)))
    }

    fn list_metadata(&self, tenant_id: ProjectId) -> Result<Vec<SecretMetadata>, SecretStoreError> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let keys = Self::scan_tenant_keys(&mut client, self.object_id, tenant_id)?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(DATA_GET_BATCH_SIZE) {
            let items = client
                .dict_get(self.object_id, chunk, false)
                .map_err(|e| SecretStoreError::Backend(format!("dict_get secrets: {e}")))?;
            for item in items.into_iter().flatten() {
                let rec = decode_checked_record(tenant_id, None, &item.value)?;
                out.push(SecretMetadata::from_record(&rec));
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn delete(&self, tenant_id: ProjectId, name: &str) -> Result<bool, SecretStoreError> {
        validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
        let key = secret_dict_key(tenant_id, name);
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let (deleted, _) = client
            .dict_delete(self.object_id, &[key.as_bytes()], true)
            .map_err(|e| SecretStoreError::Backend(format!("dict_delete secret: {e}")))?;
        Ok(deleted > 0)
    }

    fn resolve_for_worker(
        &self,
        tenant_id: ProjectId,
        names: &[String],
    ) -> Result<Vec<ResolvedSecretEntry>, SecretStoreError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut keys = Vec::with_capacity(names.len());
        for name in names {
            validate_secret_name(name).map_err(SecretStoreError::InvalidArgument)?;
            keys.push(secret_dict_key(tenant_id, name));
        }

        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let items = client
            .dict_get(self.object_id, &keys, false)
            .map_err(|e| SecretStoreError::Backend(format!("dict_get resolve secrets: {e}")))?;
        if items.len() != names.len() {
            return Err(SecretStoreError::Backend(
                "dict_get returned unexpected item count".to_owned(),
            ));
        }

        let mut resolved = Vec::with_capacity(names.len());
        for (name, maybe_item) in names.iter().zip(items) {
            let Some(item) = maybe_item else {
                return Err(SecretStoreError::NotFound(format!(
                    "secret `{name}` not found"
                )));
            };
            let rec = decode_checked_record(tenant_id, Some(name), &item.value)?;
            let entry =
                ResolvedSecretEntry::try_from_record(&rec).map_err(SecretStoreError::Backend)?;
            resolved.push(entry);
        }
        Ok(resolved)
    }
}
