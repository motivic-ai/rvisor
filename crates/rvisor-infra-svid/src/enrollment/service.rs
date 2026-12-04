//! Control-plane worker enrollment, SVID renewal, and trust bundle export service.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_common::id::{ID_PREFIX_WORKER, format_opaque_id_u64};

use crate::attest::{AttestationError, AttestorRegistry};
use crate::ca::{DEFAULT_LEAF_TTL_SECS, TrustBundleStore, TwoLoopAuthority};
use crate::identity::{SvidError, SvidId, SvidRole, SvidRoleKind};
use crate::revocation::RevocationStore;

use super::tokens::{
    IssuedJoinToken, JoinTokenClaim, JoinTokenError, JoinTokenSpec, JoinTokenStore,
};

/// Default release version stamped on enrollment responses (`#2969` / `rvisor worker join`).
pub const ENROLLMENT_SCHEMA_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Regional control-plane service endpoints returned to an enrolled worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlPlaneEndpoints {
    pub api_internal_url: String,
    pub scheduler_addr: String,
    pub edge_addr: Option<String>,
    pub data_addr: Option<String>,
    pub registry_addr: Option<String>,
    pub volume_addr: Option<String>,
}

/// Configuration for [`WorkerEnrollmentService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollmentConfig {
    /// Default region assigned to workers when neither the request nor join token specifies one.
    pub default_region: String,
    /// Lifetime (in seconds) of minted worker leaf X.509-SVIDs.
    pub leaf_ttl_secs: i64,
    /// Regional control-plane endpoints returned in [`EnrollResponse`].
    pub control_plane: ControlPlaneEndpoints,
    /// Release/schema version stamped on [`EnrollResponse`].
    pub response_version: String,
}

impl EnrollmentConfig {
    /// Constructs a configuration with [`DEFAULT_LEAF_TTL_SECS`] and [`ENROLLMENT_SCHEMA_VERSION`].
    pub fn new(default_region: impl Into<String>, control_plane: ControlPlaneEndpoints) -> Self {
        Self {
            default_region: default_region.into(),
            leaf_ttl_secs: DEFAULT_LEAF_TTL_SECS,
            control_plane,
            response_version: ENROLLMENT_SCHEMA_VERSION.to_owned(),
        }
    }
}

/// Cloud or hardware node attestation payload supplied instead of a join token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationPayload {
    /// Registered provider name (for example `"aws"`, `"gcp"`, `"bare-metal"`).
    pub provider: String,
    /// Raw attestation evidence bytes forwarded to [`AttestorRegistry::attest`].
    pub evidence: Vec<u8>,
}

/// Worker enrollment request authenticated by either a join token or node attestation.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EnrollRequest {
    pub join_token: Option<String>,
    pub attestation: Option<AttestationPayload>,
    pub region: Option<String>,
    pub az: Option<String>,
    pub spot: Option<bool>,
    pub hostname: Option<String>,
}

impl fmt::Debug for EnrollRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollRequest")
            .field("has_join_token", &self.join_token.is_some())
            .field(
                "attestation_provider",
                &self.attestation.as_ref().map(|a| a.provider.as_str()),
            )
            .field("region", &self.region)
            .field("az", &self.az)
            .field("spot", &self.spot)
            .field("hostname", &self.hostname)
            .finish()
    }
}

/// Enrollment response containing the worker's identity, PEM-encoded SVID credentials,
/// trust anchor bundle, and control-plane endpoints.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrollResponse {
    pub version: String,
    pub worker_id: String,
    pub spiffe_uri: String,
    pub svid_cert_pem: String,
    pub svid_key_pem: String,
    pub trust_bundle_pem: String,
    pub expires_at_unix_secs: u64,
    pub control_plane: ControlPlaneEndpoints,
}

impl fmt::Debug for EnrollResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrollResponse")
            .field("version", &self.version)
            .field("worker_id", &self.worker_id)
            .field("spiffe_uri", &self.spiffe_uri)
            .field("svid_cert_pem_len", &self.svid_cert_pem.len())
            .field("svid_key_pem", &"<redacted>")
            .field("trust_bundle_pem_len", &self.trust_bundle_pem.len())
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field("control_plane", &self.control_plane)
            .finish()
    }
}

/// Response returned when an authenticated worker renews its short-lived X.509-SVID.
#[derive(Clone, PartialEq, Eq)]
pub struct RenewResponse {
    pub worker_id: String,
    pub spiffe_uri: String,
    pub svid_cert_pem: String,
    pub svid_key_pem: String,
    pub trust_bundle_pem: String,
    pub expires_at_unix_secs: u64,
}

impl fmt::Debug for RenewResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenewResponse")
            .field("worker_id", &self.worker_id)
            .field("spiffe_uri", &self.spiffe_uri)
            .field("svid_cert_pem_len", &self.svid_cert_pem.len())
            .field("svid_key_pem", &"<redacted>")
            .field("trust_bundle_pem_len", &self.trust_bundle_pem.len())
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .finish()
    }
}

/// Errors returned by [`WorkerEnrollmentService`].
#[derive(Debug)]
pub enum EnrollmentError {
    /// Request was malformed or violated mutually exclusive fields.
    BadRequest(String),
    /// Caller failed authentication (bad/expired/exhausted token or failed attestation).
    Unauthorized(String),
    /// Authenticated caller is not authorized for this operation or role.
    Forbidden(String),
    /// Worker identity has been revoked.
    Revoked(String),
    /// Underlying join-token store failure.
    JoinToken(JoinTokenError),
    /// Underlying node attestation failure.
    Attestation(AttestationError),
    /// Underlying CA or X.509-SVID issuance failure.
    Svid(SvidError),
}

impl fmt::Display for EnrollmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(msg) => write!(f, "bad enrollment request: {msg}"),
            Self::Unauthorized(msg) => write!(f, "enrollment unauthorized: {msg}"),
            Self::Forbidden(msg) => write!(f, "enrollment forbidden: {msg}"),
            Self::Revoked(msg) => write!(f, "worker SVID revoked: {msg}"),
            Self::JoinToken(err) => write!(f, "join token error: {err}"),
            Self::Attestation(err) => write!(f, "attestation error: {err}"),
            Self::Svid(err) => write!(f, "SVID error: {err}"),
        }
    }
}

impl std::error::Error for EnrollmentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::JoinToken(err) => Some(err),
            Self::Attestation(err) => Some(err),
            Self::Svid(err) => Some(err),
            Self::BadRequest(_) | Self::Unauthorized(_) | Self::Forbidden(_) | Self::Revoked(_) => {
                None
            }
        }
    }
}

impl From<JoinTokenError> for EnrollmentError {
    fn from(err: JoinTokenError) -> Self {
        Self::JoinToken(err)
    }
}

impl From<AttestationError> for EnrollmentError {
    fn from(err: AttestationError) -> Self {
        Self::Attestation(err)
    }
}

impl From<SvidError> for EnrollmentError {
    fn from(err: SvidError) -> Self {
        Self::Svid(err)
    }
}

/// Control-plane service managing worker join tokens, initial enrollment, mTLS SVID renewal,
/// and trust bundle export.
pub struct WorkerEnrollmentService {
    authority: Arc<RwLock<TwoLoopAuthority>>,
    tokens: Arc<JoinTokenStore>,
    revocations: Arc<RevocationStore>,
    attestors: Option<Arc<AttestorRegistry>>,
    config: EnrollmentConfig,
    next_worker_seq: AtomicU64,
}

impl WorkerEnrollmentService {
    /// Creates a new enrollment service backed by `authority`, `tokens`, `revocations`,
    /// optional `attestors`, and `config`.
    pub fn new(
        authority: Arc<RwLock<TwoLoopAuthority>>,
        tokens: Arc<JoinTokenStore>,
        revocations: Arc<RevocationStore>,
        attestors: Option<Arc<AttestorRegistry>>,
        config: EnrollmentConfig,
    ) -> Self {
        Self {
            authority,
            tokens,
            revocations,
            attestors,
            config,
            next_worker_seq: AtomicU64::new(1),
        }
    }

    /// Mints a new short-lived join token.
    pub fn mint_join_token(
        &self,
        spec: JoinTokenSpec,
        now_unix_secs: u64,
    ) -> Result<IssuedJoinToken, EnrollmentError> {
        self.tokens
            .mint(spec, now_unix_secs)
            .map_err(EnrollmentError::JoinToken)
    }

    /// Explicitly revokes an outstanding join token by its opaque `token_id`.
    pub fn revoke_join_token(&self, token_id: &str) -> Result<(), EnrollmentError> {
        self.tokens
            .revoke(token_id)
            .map_err(EnrollmentError::JoinToken)
    }

    /// Enrolls a worker via either a single-use join token or cloud/hardware node attestation,
    /// issuing a short-lived worker X.509-SVID.
    pub fn enroll(
        &self,
        req: &EnrollRequest,
        now_unix_secs: u64,
    ) -> Result<EnrollResponse, EnrollmentError> {
        let (worker_id, svid_id) = match (&req.join_token, &req.attestation) {
            (Some(_), Some(_)) => {
                return Err(EnrollmentError::BadRequest(
                    "specify either join_token or attestation, not both".into(),
                ));
            }
            (None, None) => {
                return Err(EnrollmentError::BadRequest(
                    "either join_token or attestation is required".into(),
                ));
            }
            (Some(token), None) => self.authorize_by_join_token(token, req, now_unix_secs)?,
            (None, Some(att)) => self.authorize_by_attestation(att, req, now_unix_secs)?,
        };

        let authority = self
            .authority
            .read()
            .expect("TwoLoopAuthority lock poisoned");
        let leaf = authority.issue_leaf(
            &svid_id,
            i64::try_from(now_unix_secs).unwrap_or(i64::MAX),
            self.config.leaf_ttl_secs,
        )?;
        let trust_bundle_pem = authority.trust_bundle_store().current().to_pem();

        Ok(EnrollResponse {
            version: self.config.response_version.clone(),
            worker_id,
            spiffe_uri: svid_id.to_spiffe_uri(),
            svid_cert_pem: leaf.cert_chain_pem(),
            svid_key_pem: leaf.private_key_pem(),
            trust_bundle_pem,
            expires_at_unix_secs: u64::try_from(leaf.not_after_unix_secs).unwrap_or(0),
            control_plane: self.config.control_plane.clone(),
        })
    }

    /// Renews a worker's short-lived X.509-SVID given its verified mTLS peer [`SvidId`].
    pub fn renew(
        &self,
        peer_svid: &SvidId,
        now_unix_secs: u64,
    ) -> Result<RenewResponse, EnrollmentError> {
        let authority = self
            .authority
            .read()
            .expect("TwoLoopAuthority lock poisoned");
        if peer_svid.trust_domain != authority.trust_domain() {
            return Err(EnrollmentError::Forbidden(format!(
                "peer trust domain {:?} does not match authority trust domain {:?}",
                peer_svid.trust_domain,
                authority.trust_domain()
            )));
        }

        let role = peer_svid
            .role()
            .map_err(|e| EnrollmentError::Forbidden(format!("invalid peer SVID role: {e}")))?;
        let worker_id = match role {
            SvidRole::Worker { id, .. } => id,
            other => {
                return Err(EnrollmentError::Forbidden(format!(
                    "worker renewal requires Worker role, got {:?}",
                    other.kind()
                )));
            }
        };

        let spiffe_uri = peer_svid.to_spiffe_uri();
        if let Err(revoked) = self
            .revocations
            .check_revoked(&spiffe_uri, &[], now_unix_secs)
        {
            return Err(EnrollmentError::Revoked(revoked.to_string()));
        }

        let leaf = authority.issue_leaf(
            peer_svid,
            i64::try_from(now_unix_secs).unwrap_or(i64::MAX),
            self.config.leaf_ttl_secs,
        )?;
        let trust_bundle_pem = authority.trust_bundle_store().current().to_pem();

        Ok(RenewResponse {
            worker_id,
            spiffe_uri,
            svid_cert_pem: leaf.cert_chain_pem(),
            svid_key_pem: leaf.private_key_pem(),
            trust_bundle_pem,
            expires_at_unix_secs: u64::try_from(leaf.not_after_unix_secs).unwrap_or(0),
        })
    }

    /// Verifies that an mTLS peer [`SvidId`] belongs to this authority's trust domain,
    /// holds an authorized control-plane role, and is not revoked in [`RevocationStore`].
    pub fn authorize_admin_svid(
        &self,
        peer_svid: &SvidId,
        now_unix_secs: u64,
    ) -> Result<(), EnrollmentError> {
        let trust_domain = self
            .authority
            .read()
            .expect("TwoLoopAuthority lock poisoned")
            .trust_domain()
            .to_owned();
        if peer_svid.trust_domain != trust_domain {
            return Err(EnrollmentError::Forbidden(format!(
                "peer trust domain {:?} does not match authority trust domain {:?}",
                peer_svid.trust_domain, trust_domain
            )));
        }
        let role = peer_svid
            .role()
            .map_err(|e| EnrollmentError::Forbidden(format!("invalid peer SVID role: {e}")))?;
        if !matches!(
            role.kind(),
            SvidRoleKind::Api
                | SvidRoleKind::Scheduler
                | SvidRoleKind::Autoscaler
                | SvidRoleKind::Membership
        ) {
            return Err(EnrollmentError::Forbidden(
                "mTLS peer role is not authorized to mint join tokens".to_owned(),
            ));
        }
        let spiffe_uri = peer_svid.to_spiffe_uri();
        if let Err(revoked) = self
            .revocations
            .check_revoked(&spiffe_uri, &[], now_unix_secs)
        {
            return Err(EnrollmentError::Revoked(revoked.to_string()));
        }
        Ok(())
    }

    /// Exports all active root CA trust anchors as concatenated PEM `CERTIFICATE` blocks.
    pub fn trust_bundle_pem(&self) -> String {
        self.authority
            .read()
            .expect("TwoLoopAuthority lock poisoned")
            .trust_bundle_store()
            .current()
            .to_pem()
    }

    /// Returns the shared [`TrustBundleStore`] from the backing authority.
    pub fn trust_bundle_store(&self) -> TrustBundleStore {
        self.authority
            .read()
            .expect("TwoLoopAuthority lock poisoned")
            .trust_bundle_store()
    }

    /// Returns the backing [`JoinTokenStore`].
    pub fn tokens(&self) -> &Arc<JoinTokenStore> {
        &self.tokens
    }

    /// Returns the backing [`RevocationStore`].
    pub fn revocations(&self) -> &Arc<RevocationStore> {
        &self.revocations
    }

    /// Returns the backing [`TwoLoopAuthority`] handle.
    pub fn authority(&self) -> &Arc<RwLock<TwoLoopAuthority>> {
        &self.authority
    }

    fn allocate_worker_id(&self) -> String {
        let seq = self.next_worker_seq.fetch_add(1, Ordering::Relaxed);
        format_opaque_id_u64(ID_PREFIX_WORKER, seq)
    }

    fn authorize_by_join_token(
        &self,
        raw_token: &str,
        req: &EnrollRequest,
        now_unix_secs: u64,
    ) -> Result<(String, SvidId), EnrollmentError> {
        let claim = JoinTokenClaim {
            region: req.region.clone(),
            az: req.az.clone(),
            spot: req.spot,
        };
        let record = self
            .tokens
            .consume(raw_token, &claim, now_unix_secs)
            .map_err(EnrollmentError::JoinToken)?;

        if record.role != SvidRoleKind::Worker {
            return Err(EnrollmentError::Forbidden(format!(
                "join token is scoped to role {:?}, not Worker",
                record.role
            )));
        }

        let region = req
            .region
            .as_deref()
            .or(record.region.as_deref())
            .unwrap_or(&self.config.default_region);
        if region.trim().is_empty() {
            return Err(EnrollmentError::BadRequest(
                "region must be non-empty".into(),
            ));
        }

        let worker_id = self.allocate_worker_id();
        let role = SvidRole::worker(region, worker_id.clone());
        let trust_domain = self
            .authority
            .read()
            .expect("TwoLoopAuthority lock poisoned")
            .trust_domain()
            .to_owned();
        let svid_id = SvidId::from_role(trust_domain, &role)?;
        Ok((worker_id, svid_id))
    }

    fn authorize_by_attestation(
        &self,
        att: &AttestationPayload,
        req: &EnrollRequest,
        now_unix_secs: u64,
    ) -> Result<(String, SvidId), EnrollmentError> {
        let Some(ref attestors) = self.attestors else {
            return Err(EnrollmentError::Unauthorized(
                "node attestation is not configured".into(),
            ));
        };
        if att.provider.trim().is_empty() {
            return Err(EnrollmentError::BadRequest(
                "attestation provider must not be empty".into(),
            ));
        }
        let attested = attestors.attest(&att.provider, &att.evidence)?;
        let trust_domain = self
            .authority
            .read()
            .expect("TwoLoopAuthority lock poisoned")
            .trust_domain()
            .to_owned();
        if attested.trust_domain != trust_domain {
            return Err(EnrollmentError::Forbidden(format!(
                "attested trust domain {:?} does not match authority trust domain {:?}",
                attested.trust_domain, trust_domain
            )));
        }
        let role = attested
            .role()
            .map_err(|e| EnrollmentError::Forbidden(format!("attested role invalid: {e}")))?;
        let (attested_region, attested_id) = match role {
            SvidRole::Worker { region, id } => (region, id),
            other => {
                return Err(EnrollmentError::Forbidden(format!(
                    "attested identity must have Worker role, got {:?}",
                    other.kind()
                )));
            }
        };
        if let Some(ref requested_region) = req.region
            && requested_region != &attested_region
        {
            return Err(EnrollmentError::Forbidden(format!(
                "requested region {:?} does not match attested region {:?}",
                requested_region, attested_region
            )));
        }
        if let Err(revoked) =
            self.revocations
                .check_revoked(&attested.to_spiffe_uri(), &[], now_unix_secs)
        {
            return Err(EnrollmentError::Revoked(revoked.to_string()));
        }

        let worker_id = if attested_id.is_empty() {
            self.allocate_worker_id()
        } else {
            attested_id
        };
        let svid_id =
            SvidId::from_role(trust_domain, &SvidRole::worker(attested_region, &worker_id))?;
        Ok((worker_id, svid_id))
    }
}
