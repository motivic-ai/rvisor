//! Two-loop zero-downtime key rotation (Root CA -> rotating Intermediate CA ->
//! short-lived workload leaf SVIDs) and overlapping trust bundle verification.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rustls::sign::CertifiedKey;
use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use crate::identity::{SvidError, SvidId, validate_trust_domain};
use crate::x509::{CertParams, ParsedCert, issue_ed25519_cert};

/// Default Loop 1 intermediate CA TTL (24 hours).
pub const DEFAULT_INTERMEDIATE_TTL_SECS: i64 = 24 * 3600;
/// Default Loop 2 workload leaf SVID TTL (1 hour).
pub const DEFAULT_LEAF_TTL_SECS: i64 = 3600;
/// Default Root CA TTL (365 days).
pub const DEFAULT_ROOT_TTL_SECS: i64 = 365 * 24 * 3600;

static SERIAL_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_serial() -> Vec<u8> {
    let mut buf = [0u8; 16];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut buf[..8]);
    let seq = SERIAL_COUNTER.fetch_add(1, Ordering::Relaxed);
    buf[8..].copy_from_slice(&seq.to_be_bytes());
    // Ensure positive non-zero serial with clear high bit
    buf[0] &= 0x7f;
    if buf.iter().all(|&b| b == 0) {
        buf[15] = 1;
    }
    buf.to_vec()
}

/// Returns current wall-clock time as UTC Unix seconds.
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Ed25519 private/public keypair stored in PKCS#8 v2 DER form.
#[derive(Clone)]
pub struct Ed25519KeyMaterial {
    pkcs8_der: Vec<u8>,
    public_key: [u8; 32],
}

impl std::fmt::Debug for Ed25519KeyMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ed25519KeyMaterial")
            .field("public_key_len", &self.public_key.len())
            .finish_non_exhaustive()
    }
}

impl Ed25519KeyMaterial {
    /// Generates a fresh random Ed25519 keypair.
    pub fn generate() -> Result<Self, SvidError> {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| SvidError::Crypto("failed to generate Ed25519 keypair".into()))?;
        Self::from_pkcs8_der(pkcs8.as_ref().to_vec())
    }

    /// Loads an Ed25519 keypair from PKCS#8 DER bytes.
    pub fn from_pkcs8_der(pkcs8_der: Vec<u8>) -> Result<Self, SvidError> {
        let kp = Ed25519KeyPair::from_pkcs8(&pkcs8_der)
            .map_err(|_| SvidError::Crypto("invalid Ed25519 PKCS#8 key".into()))?;
        let mut public_key = [0u8; 32];
        public_key.copy_from_slice(kp.public_key().as_ref());
        Ok(Self {
            pkcs8_der,
            public_key,
        })
    }

    /// Returns the raw 32-byte Ed25519 public key.
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public_key
    }

    /// Returns the PKCS#8 DER bytes.
    pub fn pkcs8_der(&self) -> &[u8] {
        &self.pkcs8_der
    }

    /// Constructs a `ring` [`Ed25519KeyPair`] for signing.
    pub(crate) fn key_pair(&self) -> Result<Ed25519KeyPair, SvidError> {
        Ed25519KeyPair::from_pkcs8(&self.pkcs8_der)
            .map_err(|_| SvidError::Crypto("failed to reload Ed25519 keypair".into()))
    }

    /// Constructs a `rustls` [`SigningKey`] backed by `ring`.
    pub fn rustls_signing_key(&self) -> Result<Arc<dyn rustls::sign::SigningKey>, SvidError> {
        let key_der = PrivatePkcs8KeyDer::from(self.pkcs8_der.clone());
        rustls::crypto::ring::sign::any_eddsa_type(&key_der)
            .map_err(|e| SvidError::Crypto(format!("failed to create rustls Ed25519 signer: {e}")))
    }
}

/// A short-lived workload leaf X.509-SVID paired with its certificate chain and private key.
#[derive(Clone)]
pub struct LeafSvid {
    /// Workload SPIFFE identity embedded in the leaf URI SAN.
    pub svid_id: SvidId,
    /// Certificate chain ordered `[leaf, intermediate, ...]`.
    pub cert_chain_der: Vec<CertificateDer<'static>>,
    /// Leaf Ed25519 private key in PKCS#8 DER form.
    pub private_key_pkcs8_der: Vec<u8>,
    /// Leaf `notBefore` (UTC Unix seconds).
    pub not_before_unix_secs: i64,
    /// Leaf `notAfter` (UTC Unix seconds).
    pub not_after_unix_secs: i64,
}

impl std::fmt::Debug for LeafSvid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeafSvid")
            .field("svid_id", &self.svid_id)
            .field("chain_len", &self.cert_chain_der.len())
            .field("not_before_unix_secs", &self.not_before_unix_secs)
            .field("not_after_unix_secs", &self.not_after_unix_secs)
            .finish_non_exhaustive()
    }
}

impl LeafSvid {
    /// Converts this leaf SVID into a `rustls` [`CertifiedKey`] ready for TLS 1.3 handshakes.
    pub fn to_certified_key(&self) -> Result<Arc<CertifiedKey>, SvidError> {
        let key_mat = Ed25519KeyMaterial::from_pkcs8_der(self.private_key_pkcs8_der.clone())?;
        let signing_key = key_mat.rustls_signing_key()?;
        Ok(Arc::new(CertifiedKey::new(
            self.cert_chain_der.clone(),
            signing_key,
        )))
    }
}

/// Self-signed Ed25519 Root CA for a SPIFFE trust domain.
#[derive(Debug, Clone)]
pub struct RootCa {
    trust_domain: String,
    cn: String,
    key: Ed25519KeyMaterial,
    cert: ParsedCert,
}

impl RootCa {
    /// Generates a new self-signed Ed25519 Root CA valid for `[now_unix_secs, now_unix_secs + ttl_secs]`.
    pub fn generate(
        trust_domain: impl Into<String>,
        cn: impl Into<String>,
        now_unix_secs: i64,
        ttl_secs: i64,
    ) -> Result<Self, SvidError> {
        let trust_domain = trust_domain.into();
        validate_trust_domain(&trust_domain)?;
        if ttl_secs <= 0 {
            return Err(SvidError::X509("CA TTL must be positive".into()));
        }
        let cn = cn.into();
        let key = Ed25519KeyMaterial::generate()?;
        let serial = next_serial();
        let kp = key.key_pair()?;
        let der = issue_ed25519_cert(
            &CertParams {
                serial: &serial,
                issuer_cn: &cn,
                subject_cn: &cn,
                not_before_unix_secs: now_unix_secs,
                not_after_unix_secs: now_unix_secs + ttl_secs,
                subject_public_key: key.public_key(),
                is_ca: true,
                path_len_constraint: Some(1),
                spiffe_uri: None,
            },
            &kp,
        )?;
        let cert = ParsedCert::from_der(&der)?;
        Ok(Self {
            trust_domain,
            cn,
            key,
            cert,
        })
    }

    /// Returns the trust domain of this Root CA.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the parsed Root CA certificate.
    pub fn cert(&self) -> &ParsedCert {
        &self.cert
    }

    /// Returns the Root CA certificate in DER form.
    pub fn cert_der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.cert.raw_der.clone())
    }

    /// Returns the Root CA's Ed25519 key material.
    pub fn key_material(&self) -> &Ed25519KeyMaterial {
        &self.key
    }

    /// Signs a new [`IntermediateCa`] with `pathLenConstraint = 0`.
    pub fn issue_intermediate(
        &self,
        cn: impl Into<String>,
        now_unix_secs: i64,
        ttl_secs: i64,
    ) -> Result<IntermediateCa, SvidError> {
        if ttl_secs <= 0 {
            return Err(SvidError::X509(
                "intermediate CA TTL must be positive".into(),
            ));
        }
        let cn = cn.into();
        let key = Ed25519KeyMaterial::generate()?;
        let serial = next_serial();
        let kp = self.key.key_pair()?;
        let der = issue_ed25519_cert(
            &CertParams {
                serial: &serial,
                issuer_cn: &self.cn,
                subject_cn: &cn,
                not_before_unix_secs: now_unix_secs,
                not_after_unix_secs: now_unix_secs + ttl_secs,
                subject_public_key: key.public_key(),
                is_ca: true,
                path_len_constraint: Some(0),
                spiffe_uri: None,
            },
            &kp,
        )?;
        let cert = ParsedCert::from_der(&der)?;
        Ok(IntermediateCa {
            trust_domain: self.trust_domain.clone(),
            cn,
            key,
            cert,
        })
    }
}

/// Rotating Intermediate CA signed by a [`RootCa`] (Loop 1).
#[derive(Debug, Clone)]
pub struct IntermediateCa {
    trust_domain: String,
    cn: String,
    key: Ed25519KeyMaterial,
    cert: ParsedCert,
}

impl IntermediateCa {
    /// Returns the trust domain of this Intermediate CA.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the parsed Intermediate CA certificate.
    pub fn cert(&self) -> &ParsedCert {
        &self.cert
    }

    /// Returns the Intermediate CA certificate in DER form.
    pub fn cert_der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.cert.raw_der.clone())
    }

    /// Returns the Intermediate CA's Ed25519 key material.
    pub fn key_material(&self) -> &Ed25519KeyMaterial {
        &self.key
    }

    /// Signs a short-lived workload [`LeafSvid`] (Loop 2).
    pub fn issue_leaf(
        &self,
        svid_id: &SvidId,
        now_unix_secs: i64,
        ttl_secs: i64,
    ) -> Result<LeafSvid, SvidError> {
        if svid_id.trust_domain != self.trust_domain {
            return Err(SvidError::InvalidSpiffeUri(format!(
                "leaf trust domain {} does not match CA trust domain {}",
                svid_id.trust_domain, self.trust_domain
            )));
        }
        if ttl_secs <= 0 {
            return Err(SvidError::X509("leaf SVID TTL must be positive".into()));
        }
        let spiffe_uri = svid_id.to_spiffe_uri();
        // Validate canonical URI syntax before minting
        let _ = SvidId::parse_spiffe_uri(&spiffe_uri)?;

        let leaf_key = Ed25519KeyMaterial::generate()?;
        let serial = next_serial();
        let kp = self.key.key_pair()?;
        let not_after = now_unix_secs + ttl_secs;
        let leaf_der = issue_ed25519_cert(
            &CertParams {
                serial: &serial,
                issuer_cn: &self.cn,
                subject_cn: &spiffe_uri,
                not_before_unix_secs: now_unix_secs,
                not_after_unix_secs: not_after,
                subject_public_key: leaf_key.public_key(),
                is_ca: false,
                path_len_constraint: None,
                spiffe_uri: Some(&spiffe_uri),
            },
            &kp,
        )?;
        Ok(LeafSvid {
            svid_id: svid_id.clone(),
            cert_chain_der: vec![
                CertificateDer::from(leaf_der),
                CertificateDer::from(self.cert.raw_der.clone()),
            ],
            private_key_pkcs8_der: leaf_key.pkcs8_der().to_vec(),
            not_before_unix_secs: now_unix_secs,
            not_after_unix_secs: not_after,
        })
    }
}

/// Overlapping SPIFFE trust bundle holding active (and optional grace-period previous)
/// CA trust anchors plus optional retired CA serial revocations.
#[derive(Debug, Clone)]
pub struct TrustBundle {
    trust_domain: String,
    anchors: Vec<ParsedCert>,
    revoked_serials: HashSet<Vec<u8>>,
}

impl TrustBundle {
    /// Creates a new trust bundle for `trust_domain` from DER-encoded CA certificates.
    pub fn from_der_anchors(
        trust_domain: impl Into<String>,
        anchors_der: &[CertificateDer<'_>],
    ) -> Result<Self, SvidError> {
        let trust_domain = trust_domain.into();
        validate_trust_domain(&trust_domain)?;
        let mut anchors = Vec::with_capacity(anchors_der.len());
        for der in anchors_der {
            let parsed = ParsedCert::from_der(der.as_ref())?;
            if !parsed.is_ca {
                return Err(SvidError::TrustVerification(
                    "trust anchor certificate must have BasicConstraints cA=true".into(),
                ));
            }
            anchors.push(parsed);
        }
        Ok(Self {
            trust_domain,
            anchors,
            revoked_serials: HashSet::new(),
        })
    }

    /// Creates a trust bundle from parsed CA certificates.
    pub fn new(
        trust_domain: impl Into<String>,
        anchors: Vec<ParsedCert>,
    ) -> Result<Self, SvidError> {
        let trust_domain = trust_domain.into();
        validate_trust_domain(&trust_domain)?;
        for a in &anchors {
            if !a.is_ca {
                return Err(SvidError::TrustVerification(
                    "trust anchor certificate must have BasicConstraints cA=true".into(),
                ));
            }
        }
        Ok(Self {
            trust_domain,
            anchors,
            revoked_serials: HashSet::new(),
        })
    }

    /// Returns the trust domain governed by this bundle.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the active trust anchor certificates.
    pub fn anchors(&self) -> &[ParsedCert] {
        &self.anchors
    }

    /// Returns `true` if `serial` is marked revoked in this trust bundle.
    pub(crate) fn is_serial_revoked(&self, serial: &[u8]) -> bool {
        self.revoked_serials.contains(serial)
    }

    /// Returns the set of revoked certificate serials in this trust bundle.
    pub(crate) fn revoked_serials(&self) -> &HashSet<Vec<u8>> {
        &self.revoked_serials
    }

    /// Constructs a [`TrustBundle`] from pre-validated components (used for federated merges).
    pub(crate) fn from_parts(
        trust_domain: String,
        anchors: Vec<ParsedCert>,
        revoked_serials: HashSet<Vec<u8>>,
    ) -> Self {
        Self {
            trust_domain,
            anchors,
            revoked_serials,
        }
    }

    /// Returns a cloned bundle with an additional trust anchor (for overlap grace windows).
    pub fn with_added_anchor(&self, anchor: ParsedCert) -> Result<Self, SvidError> {
        if !anchor.is_ca {
            return Err(SvidError::TrustVerification(
                "trust anchor certificate must have BasicConstraints cA=true".into(),
            ));
        }
        let mut next = self.clone();
        next.anchors.push(anchor);
        Ok(next)
    }

    /// Returns a cloned bundle with a CA certificate serial marked retired/revoked.
    pub fn with_revoked_serial(&self, serial: Vec<u8>) -> Self {
        let mut next = self.clone();
        next.revoked_serials.insert(serial);
        next
    }

    /// Returns a cloned bundle retaining only anchors matching `predicate`.
    pub fn retain_anchors<F>(&self, mut predicate: F) -> Self
    where
        F: FnMut(&ParsedCert) -> bool,
    {
        let mut next = self.clone();
        next.anchors.retain(|a| predicate(a));
        next
    }

    /// Verifies a peer leaf certificate and its presented intermediates against this trust bundle
    /// at `now_unix_secs`, returning the authenticated [`SvidId`] on success.
    pub fn verify_leaf_chain(
        &self,
        end_entity_der: &[u8],
        intermediates_der: &[&[u8]],
        now_unix_secs: i64,
    ) -> Result<SvidId, SvidError> {
        self.verify_leaf_chain_parsed(end_entity_der, intermediates_der, now_unix_secs)
            .map(|(svid_id, _)| svid_id)
    }

    /// Like [`Self::verify_leaf_chain`], also returning the parsed leaf certificate so callers
    /// (such as revocation checks) do not need to re-parse the leaf DER.
    pub(crate) fn verify_leaf_chain_parsed(
        &self,
        end_entity_der: &[u8],
        intermediates_der: &[&[u8]],
        now_unix_secs: i64,
    ) -> Result<(SvidId, ParsedCert), SvidError> {
        let leaf = ParsedCert::from_der(end_entity_der)?;
        if leaf.is_ca {
            return Err(SvidError::TrustVerification(
                "leaf X.509-SVID must not have BasicConstraints cA=true".into(),
            ));
        }
        if !leaf.is_valid_at(now_unix_secs) {
            return Err(SvidError::TrustVerification(
                "leaf X.509-SVID is expired or not yet valid".into(),
            ));
        }
        if self.revoked_serials.contains(&leaf.serial) {
            return Err(SvidError::TrustVerification(
                "leaf X.509-SVID serial is revoked".into(),
            ));
        }

        let svid_id = leaf.spiffe_id()?;
        if svid_id.trust_domain != self.trust_domain {
            return Err(SvidError::TrustVerification(format!(
                "leaf trust domain {} does not match bundle trust domain {}",
                svid_id.trust_domain, self.trust_domain
            )));
        }

        // Parse presented intermediates (ignore any unparseable non-Ed25519 extras gracefully)
        let mut parsed_inters = Vec::with_capacity(intermediates_der.len());
        for raw in intermediates_der {
            if let Ok(c) = ParsedCert::from_der(raw) {
                parsed_inters.push(c);
            }
        }

        // Walk up the chain from `leaf` to a trusted anchor (max 4 CA hops)
        if self.verify_chain_recursive(&leaf, &parsed_inters, now_unix_secs, 0) {
            Ok((svid_id, leaf))
        } else {
            Err(SvidError::TrustVerification(
                "certificate chain did not verify against any active trust anchor".into(),
            ))
        }
    }

    fn verify_chain_recursive(
        &self,
        cert: &ParsedCert,
        intermediates: &[ParsedCert],
        now_unix_secs: i64,
        depth: u32,
    ) -> bool {
        const MAX_DEPTH: u32 = 4;
        if depth > MAX_DEPTH {
            return false;
        }

        // 1. Check if any active non-revoked trust anchor directly signed `cert`.
        for anchor in &self.anchors {
            if self.revoked_serials.contains(&anchor.serial) {
                continue;
            }
            if !anchor.is_ca || !anchor.is_valid_at(now_unix_secs) {
                continue;
            }
            if let Some(max_len) = anchor.path_len_constraint
                && depth > max_len
            {
                continue;
            }
            if anchor.subject_der == cert.issuer_der
                && cert.verify_signature_by(&anchor.public_key).is_ok()
            {
                return true;
            }
        }

        // 2. Otherwise check if a presented intermediate signed `cert` and itself chains to an anchor.
        for inter in intermediates {
            if self.revoked_serials.contains(&inter.serial) {
                continue;
            }
            if !inter.is_ca || !inter.is_valid_at(now_unix_secs) {
                continue;
            }
            if let Some(max_len) = inter.path_len_constraint
                && depth > max_len
            {
                continue;
            }
            if inter.subject_der == cert.issuer_der
                && cert.verify_signature_by(&inter.public_key).is_ok()
            {
                // Avoid trivial self-loop on a self-signed non-anchor cert
                if inter.raw_der == cert.raw_der {
                    continue;
                }
                if self.verify_chain_recursive(inter, intermediates, now_unix_secs, depth + 1) {
                    return true;
                }
            }
        }

        false
    }
}

/// Thread-safe, hot-swappable store holding the current [`TrustBundle`].
///
/// Shared by `SvidServerCertVerifier` and `SvidClientCertVerifier` so Loop 1 CA
/// rotations update trust anchors atomically across all live listeners and connectors.
#[derive(Debug, Clone)]
pub struct TrustBundleStore {
    inner: Arc<RwLock<Arc<TrustBundle>>>,
}

impl TrustBundleStore {
    /// Creates a new store initialized with `bundle`.
    pub fn new(bundle: TrustBundle) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Arc::new(bundle))),
        }
    }

    /// Returns a cheap `Arc` snapshot of the current [`TrustBundle`].
    pub fn current(&self) -> Arc<TrustBundle> {
        self.inner
            .read()
            .expect("TrustBundleStore lock poisoned")
            .clone()
    }

    /// Atomically replaces the active [`TrustBundle`].
    pub fn update(&self, bundle: TrustBundle) {
        let mut guard = self.inner.write().expect("TrustBundleStore lock poisoned");
        *guard = Arc::new(bundle);
    }
}

/// Two-loop SPIFFE Certificate Authority orchestrating:
/// - **Loop 1**: Intermediate CA (and optional Root CA) rotation with overlap grace windows.
/// - **Loop 2**: Short-lived workload leaf SVID issuance and renewal.
pub struct TwoLoopAuthority {
    trust_domain: String,
    active_root: RootCa,
    previous_root: Option<RootCa>,
    active_intermediate: IntermediateCa,
    previous_intermediate: Option<IntermediateCa>,
    intermediate_generation: u64,
    root_generation: u64,
    bundle_store: TrustBundleStore,
}

impl TwoLoopAuthority {
    /// Bootstraps a new two-loop authority with an initial Root CA and Intermediate CA.
    pub fn new(
        trust_domain: impl Into<String>,
        now_unix_secs: i64,
        root_ttl_secs: i64,
        intermediate_ttl_secs: i64,
    ) -> Result<Self, SvidError> {
        let trust_domain = trust_domain.into();
        let active_root = RootCa::generate(
            trust_domain.clone(),
            format!("rvisor-root-{trust_domain}-g1"),
            now_unix_secs,
            root_ttl_secs,
        )?;
        let active_intermediate = active_root.issue_intermediate(
            format!("rvisor-inter-{trust_domain}-g1"),
            now_unix_secs,
            intermediate_ttl_secs,
        )?;
        let bundle = TrustBundle::new(trust_domain.clone(), vec![active_root.cert().clone()])?;
        let bundle_store = TrustBundleStore::new(bundle);
        Ok(Self {
            trust_domain,
            active_root,
            previous_root: None,
            active_intermediate,
            previous_intermediate: None,
            intermediate_generation: 1,
            root_generation: 1,
            bundle_store,
        })
    }

    /// Returns the trust domain of this authority.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Returns the shared hot-swappable [`TrustBundleStore`].
    pub fn trust_bundle_store(&self) -> TrustBundleStore {
        self.bundle_store.clone()
    }

    /// Returns the currently active [`RootCa`].
    pub fn active_root(&self) -> &RootCa {
        &self.active_root
    }

    /// Returns the currently active [`IntermediateCa`].
    pub fn active_intermediate(&self) -> &IntermediateCa {
        &self.active_intermediate
    }

    /// Returns the previous [`IntermediateCa`] if currently in a Loop 1 overlap window.
    pub fn previous_intermediate(&self) -> Option<&IntermediateCa> {
        self.previous_intermediate.as_ref()
    }

    /// **Loop 1**: Rotates the Intermediate CA while keeping the previous Intermediate CA valid
    /// during the overlap grace window.
    ///
    /// Existing leaves signed by the previous intermediate and new leaves signed by the new
    /// intermediate both verify cleanly against the trust bundle until
    /// [`Self::retire_previous_intermediate`] is called.
    pub fn rotate_intermediate(
        &mut self,
        now_unix_secs: i64,
        intermediate_ttl_secs: i64,
    ) -> Result<&IntermediateCa, SvidError> {
        // If a previous intermediate was still lingering, retire it first.
        if self.previous_intermediate.is_some() {
            self.retire_previous_intermediate();
        }
        self.intermediate_generation += 1;
        let next_inter = self.active_root.issue_intermediate(
            format!(
                "rvisor-inter-{}-g{}",
                self.trust_domain, self.intermediate_generation
            ),
            now_unix_secs,
            intermediate_ttl_secs,
        )?;
        let prev = std::mem::replace(&mut self.active_intermediate, next_inter);
        self.previous_intermediate = Some(prev);
        Ok(&self.active_intermediate)
    }

    /// Ends the Loop 1 intermediate rotation overlap window by retiring/revoking the previous
    /// Intermediate CA in the shared [`TrustBundleStore`].
    pub fn retire_previous_intermediate(&mut self) {
        if let Some(prev) = self.previous_intermediate.take() {
            let current = self.bundle_store.current();
            let updated = current.with_revoked_serial(prev.cert().serial.clone());
            self.bundle_store.update(updated);
        }
    }

    /// Rotates the Root CA and mints a fresh Intermediate CA under it, adding the new Root CA
    /// to the shared [`TrustBundleStore`] alongside the previous Root CA for zero-downtime overlap.
    pub fn rotate_root(
        &mut self,
        now_unix_secs: i64,
        root_ttl_secs: i64,
        intermediate_ttl_secs: i64,
    ) -> Result<(), SvidError> {
        if self.previous_root.is_some() {
            self.retire_previous_root();
        }
        self.root_generation += 1;
        let next_root = RootCa::generate(
            self.trust_domain.clone(),
            format!(
                "rvisor-root-{}-g{}",
                self.trust_domain, self.root_generation
            ),
            now_unix_secs,
            root_ttl_secs,
        )?;
        self.intermediate_generation += 1;
        let next_inter = next_root.issue_intermediate(
            format!(
                "rvisor-inter-{}-g{}",
                self.trust_domain, self.intermediate_generation
            ),
            now_unix_secs,
            intermediate_ttl_secs,
        )?;

        // Add the new root to the overlapping trust bundle before switching active signers
        let current = self.bundle_store.current();
        let updated = current.with_added_anchor(next_root.cert().clone())?;
        self.bundle_store.update(updated);

        let prev_root = std::mem::replace(&mut self.active_root, next_root);
        let prev_inter = std::mem::replace(&mut self.active_intermediate, next_inter);
        self.previous_root = Some(prev_root);
        self.previous_intermediate = Some(prev_inter);
        Ok(())
    }

    /// Ends the Root CA overlap window by removing the previous Root CA from the shared
    /// [`TrustBundleStore`] and revoking the previous intermediate CA.
    pub fn retire_previous_root(&mut self) {
        if let Some(prev_root) = self.previous_root.take() {
            let prev_serial = prev_root.cert().serial.clone();
            let current = self.bundle_store.current();
            let mut updated = current.retain_anchors(|a| a.serial != prev_serial);
            if let Some(prev_inter) = self.previous_intermediate.take() {
                updated = updated.with_revoked_serial(prev_inter.cert().serial.clone());
            }
            self.bundle_store.update(updated);
        }
    }

    /// **Loop 2**: Issues a short-lived workload leaf SVID signed by the currently active
    /// Intermediate CA.
    pub fn issue_leaf(
        &self,
        svid_id: &SvidId,
        now_unix_secs: i64,
        leaf_ttl_secs: i64,
    ) -> Result<LeafSvid, SvidError> {
        self.active_intermediate
            .issue_leaf(svid_id, now_unix_secs, leaf_ttl_secs)
    }
}
