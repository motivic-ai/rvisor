//! Tenant secrets management and sandbox secret mounts (`#2896`).

mod client;
mod types;

pub use types::{
    ListSecretsQuery, MAX_SECRET_NAME_LEN, PutSecretRequest, SecretListResponse, SecretMetadata,
    SecretMount, SecretMountMode, SecretSubstitutionScope, validate_secret_host,
    validate_secret_name,
};
