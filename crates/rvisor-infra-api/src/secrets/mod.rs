//! Tenant-scoped encrypted `/v1/secrets` store, HTTP CRUD handlers, and internal-only
//! worker resolution (`/internal/v1/secrets/resolve`).

mod handlers;
mod json_codec;
mod model;
mod store;

#[cfg(test)]
mod tests;

pub(crate) use handlers::{dispatch_internal_secrets_resolve, dispatch_secrets};
pub use model::{
    CreateOrUpdateSecretRequest, MAX_SECRET_ALLOW_HOSTS, MAX_SECRET_NAME_LEN, MAX_SECRET_VALUE_LEN,
    ResolvedSecretEntry, SecretMetadata, SecretMountMode, parse_secret_mode, secret_mode_as_str,
    validate_allow_host, validate_secret_name,
};
pub use store::{
    DEFAULT_MAX_SECRETS_PER_TENANT, DEFAULT_SECRETS_DICT, DEFAULT_SECRETS_NAMESPACE,
    DataClientSecretStore, InMemorySecretStore, SecretStoreBackend, SecretStoreError,
    SecretStoreHandle, secret_dict_key, secret_tenant_prefix,
};
