//! Multi-tenant registry, salted API key verification, token-bucket rate limiting,
//! and per-tenant / per-tier / per-shard quota enforcement.

mod model;
mod quota;
mod registry;

#[cfg(test)]
mod tests;

pub use model::{
    ApiKeyMetadata, AuthIdentity, IssuedApiKey, QuotaDenial, ShardUsage, TenancyError,
    TenantQuotaSnapshot, TenantRecord, TierQuota, TierQuotaUsage,
};
pub use quota::QuotaReservation;
pub(crate) use quota::TokenBucket;
pub use registry::TenantRegistry;
pub(crate) use registry::{
    constant_time_eq, encode_hex, fill_random_bytes, salted_key_hash, scope_request_id_for_tenant,
};
