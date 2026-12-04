//! Operator and administrative APIs for rvisor (`/internal/v1/*`).
//!
//! Access via [`AdminClient::from_env`] (`RVISOR_INTERNAL_URL`) or [`AdminClient::new`].

pub use crate::client::AdminClient;
pub use crate::ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
};
pub use crate::registry::RegistryClient;
pub use crate::types::{
    ApiKeyMetadata, CreateTenantRequest, CustomDomainRecord, DeleteIngressRouteResponse,
    IngressLookupResponse, IngressRouteRecord, IssuedApiKey, IssuedServiceToken,
    RevokedServiceToken, ServiceAuthMode, ServiceTokenList, ServiceTokenMetadata,
    ServiceTokenScope, ShardQuotaUsage, TenantQuotaSnapshot, TenantRecord, TierQuotaConfig,
    TierQuotaUsage, UpsertIngressRouteRequest, VersionInfo, WorkerInfo,
};
