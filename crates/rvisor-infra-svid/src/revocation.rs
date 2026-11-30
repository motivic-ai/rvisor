//! Signed SVID revocation lists ([`SignedRevocationList`], [`RevocationStore`]) and
//! multi-domain trust federation ([`FederatedTrustBundle`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};

use ring::signature::{ED25519, UnparsedPublicKey};

use crate::ca::{Ed25519KeyMaterial, IntermediateCa, RootCa, TrustBundle, TrustBundleStore};
use crate::identity::{SvidError, SvidId};
use crate::x509::ParsedCert;

/// Domain-separation prefix for canonical [`SignedRevocationList`] signing bytes.
pub const REVOCATION_LIST_DOMAIN_SEPARATOR: &[u8] = b"rvisor-svid-crl-v1\0";

/// Target of an SVID revocation entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RevocationTarget {
    /// Revokes a workload identity by its canonical SPIFFE URI (`SvidId::to_spiffe_uri()`).
    SpiffeUri(String),
    /// Revokes a specific X.509 certificate by its normalized serial bytes (`ParsedCert::serial`).
    CertSerial(Vec<u8>),
}

impl fmt::Display for RevocationTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpiffeUri(uri) => f.write_str(uri),
            Self::CertSerial(serial) => {
                f.write_str("serial:")?;
                for byte in serial {
                    write!(f, "{byte:02x}")?;
                }
                Ok(())
            }
        }
    }
}

/// Reason a workload identity or leaf certificate was revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RevocationReason {
    /// No specific reason recorded.
    Unspecified = 0,
    /// Private key compromise suspected or confirmed.
    KeyCompromise = 1,
    /// Worker host was reclaimed (e.g., spot preemption or scale-down).
    WorkerReclaimed = 2,
    /// Explicit administrative eviction.
    AdminEviction = 3,
    /// Certificate was superseded by a newer issuance.
    Superseded = 4,
}

impl fmt::Display for RevocationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Unspecified => "unspecified",
            Self::KeyCompromise => "key_compromise",
            Self::WorkerReclaimed => "worker_reclaimed",
            Self::AdminEviction => "admin_eviction",
            Self::Superseded => "superseded",
        };
        f.write_str(label)
    }
}

/// A single revocation record targeting either a SPIFFE URI or a certificate serial number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevocationEntry {
    /// Identity or certificate serial revoked by this entry.
    pub target: RevocationTarget,
    /// Why the target was revoked.
    pub reason: RevocationReason,
    /// UTC Unix timestamp (seconds) when the revocation took effect.
    pub revoked_at_unix_secs: u64,
    /// Optional UTC Unix timestamp (seconds) after which this entry expires and may be pruned.
    pub expires_at_unix_secs: Option<u64>,
}

impl RevocationEntry {
    /// Returns `true` if this entry has expired at `now_unix_secs`.
    pub fn is_expired(&self, now_unix_secs: u64) -> bool {
        self.expires_at_unix_secs
            .is_some_and(|exp| now_unix_secs >= exp)
    }
}

/// Errors returned when verifying or applying signed revocation lists, or when rejecting
/// a revoked peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevocationError {
    /// Ed25519 signature did not verify against any active trust anchor in the bundle.
    InvalidSignature,
    /// Incoming revocation list sequence is not strictly greater than the current sequence.
    RollbackSequence {
        /// Currently applied sequence number.
        current: u64,
        /// Rejected incoming sequence number.
        incoming: u64,
    },
    /// Revocation list trust domain does not match the expected trust domain.
    TrustDomainMismatch {
        /// Expected trust domain.
        expected: String,
        /// Trust domain present on the signed list.
        actual: String,
    },
    /// Revocation list is stale (`now_unix_secs > next_update_unix_secs`).
    StaleList {
        /// Configured `next_update_unix_secs` on the signed list.
        next_update: u64,
        /// Current verification timestamp.
        now: u64,
    },
    /// Peer identity or leaf certificate serial is actively revoked.
    PeerRevoked {
        /// Matching revocation target.
        target: RevocationTarget,
        /// Recorded revocation reason.
        reason: RevocationReason,
    },
}

impl fmt::Display for RevocationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignature => {
                f.write_str("signed revocation list Ed25519 signature is invalid")
            }
            Self::RollbackSequence { current, incoming } => write!(
                f,
                "revocation list sequence rollback: incoming {incoming} <= current {current}"
            ),
            Self::TrustDomainMismatch { expected, actual } => write!(
                f,
                "revocation list trust domain mismatch: expected {expected}, got {actual}"
            ),
            Self::StaleList { next_update, now } => write!(
                f,
                "revocation list is stale: now ({now}) > next_update ({next_update})"
            ),
            Self::PeerRevoked { target, reason } => {
                write!(f, "peer revoked ({target}): {reason}")
            }
        }
    }
}

impl std::error::Error for RevocationError {}

/// Ed25519-signed, monotonically sequenced revocation list for a SPIFFE trust domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedRevocationList {
    /// SPIFFE trust domain governed by this revocation list.
    pub trust_domain: String,
    /// Strictly monotonic sequence number (anti-rollback).
    pub sequence: u64,
    /// UTC Unix timestamp (seconds) when the list was issued.
    pub issued_at_unix_secs: u64,
    /// UTC Unix timestamp (seconds) after which this list is considered stale.
    pub next_update_unix_secs: u64,
    /// Active revocation entries in this snapshot.
    pub entries: Vec<RevocationEntry>,
    /// 64-byte Ed25519 signature over [`Self::canonical_signing_bytes`].
    pub signature: [u8; 64],
}

impl SignedRevocationList {
    /// Constructs and signs a [`SignedRevocationList`] using `signer`.
    pub fn sign_with_key(
        trust_domain: impl Into<String>,
        sequence: u64,
        issued_at_unix_secs: u64,
        next_update_unix_secs: u64,
        entries: Vec<RevocationEntry>,
        signer: &Ed25519KeyMaterial,
    ) -> Result<Self, SvidError> {
        let mut list = Self {
            trust_domain: trust_domain.into(),
            sequence,
            issued_at_unix_secs,
            next_update_unix_secs,
            entries,
            signature: [0u8; 64],
        };
        let msg = list.canonical_signing_bytes();
        let kp = signer.key_pair()?;
        let sig = kp.sign(&msg);
        list.signature.copy_from_slice(sig.as_ref());
        Ok(list)
    }

    /// Constructs and signs a [`SignedRevocationList`] using a [`RootCa`].
    pub fn sign_with_root(
        root: &RootCa,
        sequence: u64,
        issued_at_unix_secs: u64,
        next_update_unix_secs: u64,
        entries: Vec<RevocationEntry>,
    ) -> Result<Self, SvidError> {
        Self::sign_with_key(
            root.trust_domain().to_owned(),
            sequence,
            issued_at_unix_secs,
            next_update_unix_secs,
            entries,
            root.key_material(),
        )
    }

    /// Constructs and signs a [`SignedRevocationList`] using an [`IntermediateCa`].
    pub fn sign_with_intermediate(
        intermediate: &IntermediateCa,
        sequence: u64,
        issued_at_unix_secs: u64,
        next_update_unix_secs: u64,
        entries: Vec<RevocationEntry>,
    ) -> Result<Self, SvidError> {
        Self::sign_with_key(
            intermediate.trust_domain().to_owned(),
            sequence,
            issued_at_unix_secs,
            next_update_unix_secs,
            entries,
            intermediate.key_material(),
        )
    }

    /// Produces the domain-separated canonical byte representation covered by [`Self::signature`].
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(
            REVOCATION_LIST_DOMAIN_SEPARATOR.len()
                + 4
                + self.trust_domain.len()
                + 8 * 3
                + 4
                + self.entries.len() * 48,
        );
        buf.extend_from_slice(REVOCATION_LIST_DOMAIN_SEPARATOR);
        write_len_prefixed(&mut buf, self.trust_domain.as_bytes());
        buf.extend_from_slice(&self.sequence.to_be_bytes());
        buf.extend_from_slice(&self.issued_at_unix_secs.to_be_bytes());
        buf.extend_from_slice(&self.next_update_unix_secs.to_be_bytes());
        buf.extend_from_slice(&(self.entries.len() as u32).to_be_bytes());
        for entry in &self.entries {
            match &entry.target {
                RevocationTarget::SpiffeUri(uri) => {
                    buf.push(0);
                    write_len_prefixed(&mut buf, uri.as_bytes());
                }
                RevocationTarget::CertSerial(serial) => {
                    buf.push(1);
                    write_len_prefixed(&mut buf, serial);
                }
            }
            buf.push(entry.reason as u8);
            buf.extend_from_slice(&entry.revoked_at_unix_secs.to_be_bytes());
            match entry.expires_at_unix_secs {
                None => buf.push(0),
                Some(exp) => {
                    buf.push(1);
                    buf.extend_from_slice(&exp.to_be_bytes());
                }
            }
        }
        buf
    }

    /// Verifies trust domain, freshness (`now_unix_secs <= next_update_unix_secs`), and Ed25519
    /// signature against any active, non-revoked trust anchor in `bundle`.
    pub fn verify_against_bundle(
        &self,
        bundle: &TrustBundle,
        now_unix_secs: u64,
    ) -> Result<(), RevocationError> {
        if self.trust_domain != bundle.trust_domain() {
            return Err(RevocationError::TrustDomainMismatch {
                expected: bundle.trust_domain().to_owned(),
                actual: self.trust_domain.clone(),
            });
        }
        if now_unix_secs > self.next_update_unix_secs {
            return Err(RevocationError::StaleList {
                next_update: self.next_update_unix_secs,
                now: now_unix_secs,
            });
        }

        let msg = self.canonical_signing_bytes();
        let now_i64 = i64::try_from(now_unix_secs).unwrap_or(i64::MAX);
        for anchor in bundle.anchors() {
            if bundle.is_serial_revoked(&anchor.serial) || !anchor.is_valid_at(now_i64) {
                continue;
            }
            let pk = UnparsedPublicKey::new(&ED25519, &anchor.public_key);
            if pk.verify(&msg, &self.signature).is_ok() {
                return Ok(());
            }
        }

        Err(RevocationError::InvalidSignature)
    }

    /// Verifies trust domain, freshness, and Ed25519 signature directly against `public_key`.
    pub fn verify_with_public_key(
        &self,
        public_key: &[u8; 32],
        expected_trust_domain: &str,
        now_unix_secs: u64,
    ) -> Result<(), RevocationError> {
        if self.trust_domain != expected_trust_domain {
            return Err(RevocationError::TrustDomainMismatch {
                expected: expected_trust_domain.to_owned(),
                actual: self.trust_domain.clone(),
            });
        }
        if now_unix_secs > self.next_update_unix_secs {
            return Err(RevocationError::StaleList {
                next_update: self.next_update_unix_secs,
                now: now_unix_secs,
            });
        }
        let msg = self.canonical_signing_bytes();
        let pk = UnparsedPublicKey::new(&ED25519, public_key);
        pk.verify(&msg, &self.signature)
            .map_err(|_| RevocationError::InvalidSignature)
    }
}

fn write_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
}

#[derive(Debug, Default)]
struct RevocationStoreState {
    sequence: u64,
    by_spiffe_uri: HashMap<String, RevocationEntry>,
    by_serial: HashMap<Vec<u8>, RevocationEntry>,
}

/// Thread-safe, hot-updatable revocation store for a single SPIFFE trust domain.
///
/// Shared across TLS verifiers (`SvidClientCertVerifier`, `SvidServerCertVerifier`) so newly
/// applied [`SignedRevocationList`] updates take effect immediately on all subsequent handshakes.
#[derive(Debug, Clone)]
pub struct RevocationStore {
    trust_domain: String,
    inner: Arc<RwLock<RevocationStoreState>>,
}

impl RevocationStore {
    /// Creates an empty revocation store for `trust_domain` at sequence `0`.
    pub fn new(trust_domain: impl Into<String>) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            inner: Arc::new(RwLock::new(RevocationStoreState::default())),
        }
    }

    /// Returns the trust domain governed by this store.
    pub fn trust_domain(&self) -> &str {
        &self.trust_domain
    }

    /// Verifies `list` against `bundle` at `now_unix_secs`, rejects sequence rollbacks
    /// (`list.sequence <= current_sequence`), and atomically replaces the active revocation entries.
    pub fn apply_signed_list(
        &self,
        list: &SignedRevocationList,
        bundle: &TrustBundle,
        now_unix_secs: u64,
    ) -> Result<(), RevocationError> {
        if list.trust_domain != self.trust_domain {
            return Err(RevocationError::TrustDomainMismatch {
                expected: self.trust_domain.clone(),
                actual: list.trust_domain.clone(),
            });
        }
        list.verify_against_bundle(bundle, now_unix_secs)?;

        let mut next_by_uri = HashMap::new();
        let mut next_by_serial = HashMap::new();
        for entry in &list.entries {
            match &entry.target {
                RevocationTarget::SpiffeUri(uri) => {
                    next_by_uri.insert(uri.clone(), entry.clone());
                }
                RevocationTarget::CertSerial(serial) => {
                    next_by_serial.insert(serial.clone(), entry.clone());
                }
            }
        }

        let mut guard = self.inner.write().expect("RevocationStore lock poisoned");
        if list.sequence <= guard.sequence {
            return Err(RevocationError::RollbackSequence {
                current: guard.sequence,
                incoming: list.sequence,
            });
        }
        guard.sequence = list.sequence;
        guard.by_spiffe_uri = next_by_uri;
        guard.by_serial = next_by_serial;
        Ok(())
    }

    /// Inserts a local in-process revocation entry immediately (useful for emergency local
    /// revocations or deterministic tests).
    pub fn revoke_local(&self, entry: RevocationEntry) {
        let mut guard = self.inner.write().expect("RevocationStore lock poisoned");
        match &entry.target {
            RevocationTarget::SpiffeUri(uri) => {
                guard.by_spiffe_uri.insert(uri.clone(), entry);
            }
            RevocationTarget::CertSerial(serial) => {
                guard.by_serial.insert(serial.clone(), entry);
            }
        }
    }

    /// Returns the matching [`RevocationReason`] if either `spiffe_uri` or `serial` is actively
    /// revoked at `now_unix_secs`, ignoring expired entries.
    pub fn is_revoked(
        &self,
        spiffe_uri: &str,
        serial: &[u8],
        now_unix_secs: u64,
    ) -> Option<RevocationReason> {
        self.find_active_revocation(spiffe_uri, serial, now_unix_secs)
            .map(|(_, reason)| reason)
    }

    /// Checks whether `spiffe_uri` or `serial` is actively revoked at `now_unix_secs`,
    /// returning `Err(RevocationError::PeerRevoked { .. })` if so.
    pub fn check_revoked(
        &self,
        spiffe_uri: &str,
        serial: &[u8],
        now_unix_secs: u64,
    ) -> Result<(), RevocationError> {
        if let Some((target, reason)) =
            self.find_active_revocation(spiffe_uri, serial, now_unix_secs)
        {
            Err(RevocationError::PeerRevoked { target, reason })
        } else {
            Ok(())
        }
    }

    fn find_active_revocation(
        &self,
        spiffe_uri: &str,
        serial: &[u8],
        now_unix_secs: u64,
    ) -> Option<(RevocationTarget, RevocationReason)> {
        let guard = self.inner.read().expect("RevocationStore lock poisoned");
        if let Some(entry) = guard.by_spiffe_uri.get(spiffe_uri)
            && !entry.is_expired(now_unix_secs)
        {
            return Some((entry.target.clone(), entry.reason));
        }
        if let Some(entry) = guard.by_serial.get(serial)
            && !entry.is_expired(now_unix_secs)
        {
            return Some((entry.target.clone(), entry.reason));
        }
        None
    }

    /// Removes all entries whose `expires_at_unix_secs` has elapsed at `now_unix_secs`,
    /// returning the number of entries pruned.
    pub fn prune_expired(&self, now_unix_secs: u64) -> usize {
        let mut guard = self.inner.write().expect("RevocationStore lock poisoned");
        let before = guard.by_spiffe_uri.len() + guard.by_serial.len();
        guard
            .by_spiffe_uri
            .retain(|_, entry| !entry.is_expired(now_unix_secs));
        guard
            .by_serial
            .retain(|_, entry| !entry.is_expired(now_unix_secs));
        let after = guard.by_spiffe_uri.len() + guard.by_serial.len();
        before - after
    }

    /// Returns the sequence number of the most recently applied [`SignedRevocationList`].
    pub fn current_sequence(&self) -> u64 {
        self.inner
            .read()
            .expect("RevocationStore lock poisoned")
            .sequence
    }

    /// Returns the total number of stored revocation entries (including unpruned expired entries).
    pub fn len(&self) -> usize {
        let guard = self.inner.read().expect("RevocationStore lock poisoned");
        guard.by_spiffe_uri.len() + guard.by_serial.len()
    }

    /// Returns `true` if no revocation entries are currently stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone)]
struct FederatedDomainEntry {
    bundle: TrustBundleStore,
    revocations: Option<Arc<RevocationStore>>,
}

/// Thread-safe multi-domain SPIFFE trust registry for cross-region / cross-cluster federation.
///
/// Maps each registered `trust_domain` to its live [`TrustBundleStore`] and optional
/// [`RevocationStore`], enforcing strict per-domain CA boundaries and independent revocations.
#[derive(Debug, Clone, Default)]
pub struct FederatedTrustBundle {
    domains: Arc<RwLock<BTreeMap<String, FederatedDomainEntry>>>,
}

impl FederatedTrustBundle {
    /// Creates an empty federated trust registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces the trust bundle and optional revocation store for `trust_domain`.
    pub fn register_domain(
        &self,
        trust_domain: impl Into<String>,
        bundle: TrustBundleStore,
        revocations: Option<Arc<RevocationStore>>,
    ) {
        let mut guard = self
            .domains
            .write()
            .expect("FederatedTrustBundle lock poisoned");
        guard.insert(
            trust_domain.into(),
            FederatedDomainEntry {
                bundle,
                revocations,
            },
        );
    }

    /// Removes `trust_domain` from the registry, returning `true` if it was present.
    pub fn remove_domain(&self, trust_domain: &str) -> bool {
        let mut guard = self
            .domains
            .write()
            .expect("FederatedTrustBundle lock poisoned");
        guard.remove(trust_domain).is_some()
    }

    /// Returns all currently registered trust domain names in sorted order.
    pub fn domains(&self) -> Vec<String> {
        self.domains
            .read()
            .expect("FederatedTrustBundle lock poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// Returns a snapshot of the current [`TrustBundle`] registered for `trust_domain`.
    pub fn trust_bundle_for(&self, trust_domain: &str) -> Option<TrustBundle> {
        let guard = self
            .domains
            .read()
            .expect("FederatedTrustBundle lock poisoned");
        guard
            .get(trust_domain)
            .map(|entry| (*entry.bundle.current()).clone())
    }

    /// Returns the [`RevocationStore`] registered for `trust_domain`, if any.
    pub fn revocation_store_for(&self, trust_domain: &str) -> Option<Arc<RevocationStore>> {
        let guard = self
            .domains
            .read()
            .expect("FederatedTrustBundle lock poisoned");
        guard
            .get(trust_domain)
            .and_then(|entry| entry.revocations.clone())
    }

    /// Unions all root CA anchors (and retired CA serials) from all registered trust domains into
    /// a single [`TrustBundle`] for TLS verification.
    ///
    /// Note: to enforce strict per-domain CA boundaries (preventing a CA in domain A from signing
    /// leaves claiming to be in domain B), use [`Self::verify_federated_peer`].
    pub fn merged_trust_bundle(&self) -> TrustBundle {
        let guard = self
            .domains
            .read()
            .expect("FederatedTrustBundle lock poisoned");
        let mut anchors = Vec::new();
        let mut revoked_serials = HashSet::new();
        for entry in guard.values() {
            let bundle = entry.bundle.current();
            anchors.extend(bundle.anchors().iter().cloned());
            revoked_serials.extend(bundle.revoked_serials().iter().cloned());
        }
        let label = if guard.len() == 1 {
            guard
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "federated".to_owned())
        } else {
            "federated".to_owned()
        };
        TrustBundle::from_parts(label, anchors, revoked_serials)
    }

    /// Checks whether `spiffe_uri` or `serial` is revoked in `trust_domain`'s registered
    /// [`RevocationStore`], if one is configured.
    pub fn check_revoked(
        &self,
        trust_domain: &str,
        spiffe_uri: &str,
        serial: &[u8],
        now_unix_secs: u64,
    ) -> Result<(), RevocationError> {
        let store = self.revocation_store_for(trust_domain);
        if let Some(store) = store {
            store.check_revoked(spiffe_uri, serial, now_unix_secs)
        } else {
            Ok(())
        }
    }

    /// Verifies a peer leaf certificate chain against the registered trust bundle for the leaf's
    /// SPIFFE trust domain, and enforces that domain's [`RevocationStore`] if configured.
    ///
    /// Rejects peers belonging to unregistered trust domains and prevents cross-domain CA
    /// forgery by verifying strictly against the leaf's own trust domain anchors.
    pub fn verify_federated_peer(
        &self,
        end_entity_der: &[u8],
        intermediates_der: &[&[u8]],
        now_unix_secs: i64,
    ) -> Result<SvidId, SvidError> {
        let leaf = ParsedCert::from_der(end_entity_der)?;
        let svid_id = leaf.spiffe_id()?;

        let (bundle, revocations) = {
            let guard = self
                .domains
                .read()
                .expect("FederatedTrustBundle lock poisoned");
            let entry = guard.get(&svid_id.trust_domain).ok_or_else(|| {
                SvidError::TrustVerification(format!(
                    "unregistered trust domain: {}",
                    svid_id.trust_domain
                ))
            })?;
            (entry.bundle.current(), entry.revocations.clone())
        };

        let verified_id =
            bundle.verify_leaf_chain(end_entity_der, intermediates_der, now_unix_secs)?;

        if let Some(store) = revocations {
            let spiffe_uri = verified_id.to_spiffe_uri();
            let now_u64 = u64::try_from(now_unix_secs).unwrap_or(0);
            if let Err(err) = store.check_revoked(&spiffe_uri, &leaf.serial, now_u64) {
                return Err(SvidError::TrustVerification(err.to_string()));
            }
        }

        Ok(verified_id)
    }
}
