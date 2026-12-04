//! Provider-keyed registry dispatching attestation evidence to registered [`NodeAttestor`]s.

use std::collections::HashMap;
use std::sync::Arc;

use crate::identity::SvidId;

use super::{AttestationError, NodeAttestor};

/// Registry dispatching node attestation requests by provider name
/// (`"aws"`, `"bare-metal"`, `"static-token"`, etc.).
#[derive(Default)]
pub struct AttestorRegistry {
    attestors: HashMap<String, Arc<dyn NodeAttestor>>,
}

impl AttestorRegistry {
    /// Creates an empty [`AttestorRegistry`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a [`NodeAttestor`] under its [`NodeAttestor::provider`] key.
    pub fn register(&mut self, attestor: Arc<dyn NodeAttestor>) {
        self.attestors
            .insert(attestor.provider().to_owned(), attestor);
    }

    /// Looks up a registered attestor by provider name.
    pub fn get(&self, provider: &str) -> Option<&Arc<dyn NodeAttestor>> {
        self.attestors.get(provider)
    }

    /// Dispatches attestation evidence to the registered attestor for `provider`.
    pub fn attest(&self, provider: &str, evidence: &[u8]) -> Result<SvidId, AttestationError> {
        let attestor = self
            .attestors
            .get(provider)
            .ok_or(AttestationError::Unconfigured)?;
        attestor.attest(evidence)
    }
}
