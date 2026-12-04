//! Operator and administrative APIs for rvisor.
//!
//! Access via [`crate::Client::admin`] or [`AdminClient::new`].

pub use crate::client::AdminClient;
pub use crate::ingress_certs::{
    AcmeChallengeRecord, CertificateList, CertificateMetadata, StoreCertificateRequest,
};
pub use crate::registry::RegistryClient;
pub use crate::types::{
    ApiKeyMetadata, CreateTenantRequest, CustomDomainRecord, DeleteIngressRouteResponse,
    FrontendQuotasResponse, FrontendSandboxItem, FrontendSandboxResponse,
    FrontendSandboxesResponse, FrontendSandboxesSummary, FrontendWorkersResponse,
    FrontendWorkersSummary, IngressLookupResponse, IngressRouteRecord, IssuedApiKey,
    IssuedServiceToken, RevokedServiceToken, ServiceAuthMode, ServiceTokenList,
    ServiceTokenMetadata, ServiceTokenScope, ShardQuotaUsage, TenantQuotaSnapshot, TenantRecord,
    TierQuotaConfig, TierQuotaUsage, UpsertIngressRouteRequest, WorkerInfo,
};
