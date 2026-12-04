//! Tenant-isolated sandbox alias directory, shared-address ingress name & custom-domain
//! ownership directory, sandbox tunnel registry, and redacted certificate key source.

mod aliases;
mod certs;
mod hostname;
mod ingress_model;
mod ingress_store;
mod tunnels;

#[cfg(test)]
mod tests;

pub(crate) use aliases::private_network_id;
pub use aliases::{
    AliasBinding, DEFAULT_APPS_DOMAIN, DirectoryError, MAX_TUNNELS_PER_JOB, MAX_TUNNELS_TOTAL,
    PLATFORM_WILDCARD_CERT_ID, PLATFORM_WILDCARD_TENANT_ID, TenantAliasDirectory,
};
pub use certs::{CertificateKeySource, CertificateMaterial, CertificateMetadata, PrivateKeyBytes};
pub use hostname::{normalize_dns_label, normalize_hostname};
pub use ingress_model::{
    AcmeHttp01Challenge, BalancingPolicy, CustomDomainRecord, DomainKind, DomainOwnership,
    ExposureMode, IngressLookupOutcome, IngressLookupRecord, IngressRouteRecord,
    IngressServiceLookup, IngressTarget, IngressTlsMode, MAX_RELEASED_LABELS_PER_TENANT,
    RELEASED_LABEL_HOLD, ReplicaAddress, ReplicaEndpoint, ReplicaState,
};
pub(crate) use ingress_model::{
    JobTunnelCreateOutcome, JobTunnelError, JobTunnelRecord, JobTunnelRotateError,
    PatchUpsertOutcome, ReplicaPoolPatch, parse_directory_epoch,
};
pub use ingress_store::IngressDirectory;
