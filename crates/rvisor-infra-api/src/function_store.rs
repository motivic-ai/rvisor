//! Pluggable backing seam for [`crate::FunctionPoolStore`].
//!
//! Isolates function pool persistence behind [`FunctionStoreBacking`] (load all, read one,
//! compare-and-set one) with an in-memory default ([`MemoryFunctionBacking`]) and typed errors
//! for store unavailability and lost compare-and-set races.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::RwLock;
use std::time::Duration;

use rvisor_protocol::TenantId;

use crate::functions::{FunctionPoolEntry, validate_function_name};

/// Response header attached to `/v1/functions*` and `/v1/internal/functions` read responses
/// when the backing store is unreachable and the response is served from the local cache.
pub const FUNCTION_CACHE_AGE_HEADER: &str = "X-Rvisor-Cache-Age-Ms";

/// Background poll interval for refreshing the in-process function pool cache from the backing.
pub const FUNCTION_STORE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum compare-and-set retries per mutation before answering `503` with a retryable code.
pub(crate) const MAX_FUNCTION_CAS_RETRIES: usize = 64;

/// Format the backing key (`<tenant_id>/<name>`) for one function pool entry.
pub(crate) fn function_store_key(tenant_id: TenantId, name: &str) -> String {
    format!("{tenant_id}/{name}")
}

/// Parse a `<tenant_id>/<name>` backing key, rejecting malformed keys.
pub(crate) fn parse_function_store_key(key: &str) -> Option<(TenantId, String)> {
    let (tid_str, name) = key.split_once('/')?;
    let tenant_id = tid_str.parse::<TenantId>().ok()?;
    validate_function_name(name).ok()?;
    Some((tenant_id, name.to_owned()))
}

/// Error returned by a [`FunctionStoreBacking`] operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FunctionBackingError {
    /// The backing store could not be reached or failed a transport/quorum operation.
    #[allow(dead_code)]
    Unavailable(String),
    /// Compare-and-set did not match the stored entry; carries the latest entry observed.
    CasMismatch {
        current: Option<Box<FunctionPoolEntry>>,
    },
}

impl fmt::Display for FunctionBackingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "function store unavailable: {msg}"),
            Self::CasMismatch { .. } => f.write_str("function store compare-and-set mismatch"),
        }
    }
}

impl std::error::Error for FunctionBackingError {}

/// Backing store seam for [`crate::FunctionPoolStore`].
pub(crate) trait FunctionStoreBacking: Send + Sync {
    /// Load every stored function pool entry.
    fn load_all(&self) -> Result<Vec<(String, FunctionPoolEntry)>, FunctionBackingError>;

    /// Read one function pool entry by `<tenant_id>/<name>` key.
    fn get(&self, key: &str) -> Result<Option<FunctionPoolEntry>, FunctionBackingError>;

    /// Atomically replace `key` when the stored value equals `expected` (`None` = absent).
    /// Passing `new_value = None` deletes the key.
    fn cas(
        &self,
        key: &str,
        expected: Option<&FunctionPoolEntry>,
        new_value: Option<&FunctionPoolEntry>,
    ) -> Result<(), FunctionBackingError>;
}

/// Default in-process memory backing for [`crate::FunctionPoolStore`].
#[derive(Default)]
pub(crate) struct MemoryFunctionBacking {
    entries: RwLock<BTreeMap<String, FunctionPoolEntry>>,
}

impl MemoryFunctionBacking {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl FunctionStoreBacking for MemoryFunctionBacking {
    fn load_all(&self) -> Result<Vec<(String, FunctionPoolEntry)>, FunctionBackingError> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    fn get(&self, key: &str) -> Result<Option<FunctionPoolEntry>, FunctionBackingError> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(key).cloned())
    }

    fn cas(
        &self,
        key: &str,
        expected: Option<&FunctionPoolEntry>,
        new_value: Option<&FunctionPoolEntry>,
    ) -> Result<(), FunctionBackingError> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let current = guard.get(key);
        if current != expected {
            return Err(FunctionBackingError::CasMismatch {
                current: current.cloned().map(Box::new),
            });
        }
        match new_value {
            Some(entry) => {
                guard.insert(key.to_owned(), entry.clone());
            }
            None => {
                guard.remove(key);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;
    use crate::functions::{
        FunctionPoolError, FunctionPoolRecord, FunctionPoolStore, FunctionPoolUpdate,
    };

    struct ToggleBacking {
        inner: MemoryFunctionBacking,
        down: AtomicBool,
        inject_cas_miss: AtomicUsize,
    }

    impl ToggleBacking {
        fn new() -> Self {
            Self {
                inner: MemoryFunctionBacking::new(),
                down: AtomicBool::new(false),
                inject_cas_miss: AtomicUsize::new(0),
            }
        }
    }

    impl FunctionStoreBacking for ToggleBacking {
        fn load_all(&self) -> Result<Vec<(String, FunctionPoolEntry)>, FunctionBackingError> {
            if self.down.load(Ordering::Acquire) {
                return Err(FunctionBackingError::Unavailable("down".to_owned()));
            }
            self.inner.load_all()
        }

        fn get(&self, key: &str) -> Result<Option<FunctionPoolEntry>, FunctionBackingError> {
            if self.down.load(Ordering::Acquire) {
                return Err(FunctionBackingError::Unavailable("down".to_owned()));
            }
            self.inner.get(key)
        }

        fn cas(
            &self,
            key: &str,
            expected: Option<&FunctionPoolEntry>,
            new_value: Option<&FunctionPoolEntry>,
        ) -> Result<(), FunctionBackingError> {
            if self.down.load(Ordering::Acquire) {
                return Err(FunctionBackingError::Unavailable("down".to_owned()));
            }
            let remaining = self.inject_cas_miss.load(Ordering::Acquire);
            if remaining > 0
                && self
                    .inject_cas_miss
                    .compare_exchange(
                        remaining,
                        remaining - 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                let current = self.inner.get(key)?;
                return Err(FunctionBackingError::CasMismatch {
                    current: current.map(Box::new),
                });
            }
            self.inner.cas(key, expected, new_value)
        }
    }

    #[test]
    fn seam_retries_cas_mismatch_and_degrades_on_unavailable() {
        let backing = Arc::new(ToggleBacking::new());
        let store = FunctionPoolStore::with_backing(backing.clone(), None);

        let mut rec = FunctionPoolRecord::new(7, "fn-a", 10);
        rec.image = Some("img:v1".to_owned());
        store.create(rec).unwrap();

        // Inject 3 spurious CAS mismatches; update must retry and succeed.
        backing.inject_cas_miss.store(3, Ordering::Release);
        let updated = store
            .update(
                7,
                "fn-a",
                FunctionPoolUpdate {
                    min_replicas: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.min_replicas, 2);
        assert_eq!(backing.inject_cas_miss.load(Ordering::Acquire), 0);
        assert!(store.stale_cache_age_ms().is_none());

        // Take backing down: mutations return Unavailable; reads still serve cache with age.
        backing.down.store(true, Ordering::Release);
        let err = store
            .update(
                7,
                "fn-a",
                FunctionPoolUpdate {
                    min_replicas: Some(3),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, FunctionPoolError::Unavailable(_)));
        assert!(store.stale_cache_age_ms().is_some());
        assert_eq!(store.get(7, "fn-a").unwrap().min_replicas, 2);

        // Bring backing back up and poll: degraded clears and mutations succeed.
        backing.down.store(false, Ordering::Release);
        assert!(store.poll_now());
        assert!(store.stale_cache_age_ms().is_none());
        let updated = store
            .update(
                7,
                "fn-a",
                FunctionPoolUpdate {
                    min_replicas: Some(3),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.min_replicas, 3);
    }

    #[test]
    fn seam_exhausted_cas_retries_returns_conflict() {
        let backing = Arc::new(ToggleBacking::new());
        let store = FunctionPoolStore::with_backing(backing.clone(), None);

        let mut rec = FunctionPoolRecord::new(7, "fn-b", 11);
        rec.image = Some("img:v1".to_owned());
        store.create(rec).unwrap();

        backing
            .inject_cas_miss
            .store(MAX_FUNCTION_CAS_RETRIES + 5, Ordering::Release);
        let err = store
            .update(
                7,
                "fn-b",
                FunctionPoolUpdate {
                    min_replicas: Some(1),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, FunctionPoolError::Conflict(_)));
    }
}
