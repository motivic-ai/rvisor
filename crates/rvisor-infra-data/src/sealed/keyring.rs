//! Master key material and versioned [`KeyRing`] with strict file-permission enforcement and
//! atomic hot-reload support.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::RwLock;

use ring::aead::{AES_256_GCM, LessSafeKey, UnboundKey};
use rvisor_common::hex;

use super::zeroize_bytes;
use crate::error::DataError;

/// 256-bit symmetric master key for AES-256-GCM envelope encryption.
///
/// Key bytes are redacted from [`fmt::Debug`] and overwritten with zeros on [`Drop`].
pub struct MasterKey {
    bytes: [u8; 32],
}

impl MasterKey {
    /// Wrap a 32-byte AES-256 master key.
    pub fn new(bytes: [u8; 32]) -> Self {
        Self { bytes }
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([REDACTED])")
    }
}

impl Drop for MasterKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.bytes);
    }
}

struct KeyEntry {
    _master: MasterKey,
    aead: LessSafeKey,
}

/// Versioned set of AES-256-GCM master keys indexed by non-zero `u32` key IDs.
///
/// New writes seal under `primary_key_id`; reads unseal with whichever key ID is recorded in the
/// envelope header, enabling zero-downtime key rotation and background rewrapping.
pub struct KeyRing {
    primary_key_id: u32,
    keys: BTreeMap<u32, KeyEntry>,
}

impl fmt::Debug for KeyRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key_ids: Vec<u32> = self.keys.keys().copied().collect();
        f.debug_struct("KeyRing")
            .field("primary_key_id", &self.primary_key_id)
            .field("key_ids", &key_ids)
            .finish()
    }
}

impl KeyRing {
    /// Construct a [`KeyRing`] from `primary_key_id` and `keys`.
    ///
    /// Rejects `primary_key_id == 0`, any `key_id == 0`, empty key maps, or a `primary_key_id`
    /// absent from `keys`.
    pub fn new(primary_key_id: u32, keys: BTreeMap<u32, MasterKey>) -> Result<Self, DataError> {
        if primary_key_id == 0 {
            return Err(DataError::InvalidArgument(
                "primary encryption key_id must be non-zero".into(),
            ));
        }
        if keys.is_empty() {
            return Err(DataError::InvalidArgument(
                "encryption key ring must contain at least one key".into(),
            ));
        }
        if keys.contains_key(&0) {
            return Err(DataError::InvalidArgument(
                "encryption key_id 0 is reserved and not permitted".into(),
            ));
        }
        if !keys.contains_key(&primary_key_id) {
            return Err(DataError::InvalidArgument(format!(
                "primary encryption key_id {primary_key_id} is not present in key ring"
            )));
        }

        let mut built = BTreeMap::new();
        for (id, master) in keys {
            let unbound = UnboundKey::new(&AES_256_GCM, master.as_bytes()).map_err(|_| {
                DataError::InternalError(format!("failed to initialize AES-256-GCM key {id}"))
            })?;
            built.insert(
                id,
                KeyEntry {
                    _master: master,
                    aead: LessSafeKey::new(unbound),
                },
            );
        }

        Ok(Self {
            primary_key_id,
            keys: built,
        })
    }

    /// Construct a single-key [`KeyRing`] with the given non-zero `key_id` and 32-byte key.
    pub fn single(key_id: u32, raw_key: [u8; 32]) -> Result<Self, DataError> {
        let mut keys = BTreeMap::new();
        keys.insert(key_id, MasterKey::new(raw_key));
        Self::new(key_id, keys)
    }

    /// Active primary key ID used for new `seal` / `rewrap` operations.
    pub fn primary_key_id(&self) -> u32 {
        self.primary_key_id
    }

    /// All key IDs loaded in this ring, in ascending order.
    pub fn key_ids(&self) -> Vec<u32> {
        self.keys.keys().copied().collect()
    }

    /// Returns `true` if `key_id` is present in this ring.
    pub fn contains_key(&self, key_id: u32) -> bool {
        self.keys.contains_key(&key_id)
    }

    /// Number of keys currently in the ring.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` if the ring has no keys (always `false` for a constructed `KeyRing`).
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub(crate) fn primary_aead(&self) -> (u32, &LessSafeKey) {
        let entry = self
            .keys
            .get(&self.primary_key_id)
            .expect("primary_key_id validated on KeyRing construction");
        (self.primary_key_id, &entry.aead)
    }

    pub(crate) fn aead_for(&self, key_id: u32) -> Option<&LessSafeKey> {
        self.keys.get(&key_id).map(|e| &e.aead)
    }

    /// Parse a key ring from the strict line-oriented text format:
    ///
    /// - Blank lines and `#`-prefixed comments are ignored.
    /// - Optional `primary:<u32>` directive (at most once); if omitted, the first key line is
    ///   selected as primary.
    /// - Key entries have the form `<u32>:<64 hex chars>` (32-byte AES-256 key).
    /// - Duplicate key IDs, `key_id == 0`, non-32-byte keys, invalid hex, malformed lines, or an
    ///   empty ring are rejected.
    pub fn parse(contents: &str) -> Result<Self, DataError> {
        let mut explicit_primary: Option<u32> = None;
        let mut first_key_id: Option<u32> = None;
        let mut keys: BTreeMap<u32, MasterKey> = BTreeMap::new();

        for (idx, raw_line) in contents.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((lhs, rhs)) = line.split_once(':') else {
                return Err(DataError::InvalidArgument(format!(
                    "encryption key file line {line_no}: expected `<key_id>:<64 hex>` or `primary:<key_id>`"
                )));
            };
            let lhs = lhs.trim();
            let rhs = rhs.trim();
            if lhs == "primary" {
                if explicit_primary.is_some() {
                    return Err(DataError::InvalidArgument(format!(
                        "encryption key file line {line_no}: duplicate `primary:` directive"
                    )));
                }
                let id = rhs.parse::<u32>().map_err(|_| {
                    DataError::InvalidArgument(format!(
                        "encryption key file line {line_no}: invalid primary key_id `{rhs}`"
                    ))
                })?;
                if id == 0 {
                    return Err(DataError::InvalidArgument(format!(
                        "encryption key file line {line_no}: primary key_id must be non-zero"
                    )));
                }
                explicit_primary = Some(id);
                continue;
            }

            let id = lhs.parse::<u32>().map_err(|_| {
                DataError::InvalidArgument(format!(
                    "encryption key file line {line_no}: invalid key_id `{lhs}`"
                ))
            })?;
            if id == 0 {
                return Err(DataError::InvalidArgument(format!(
                    "encryption key file line {line_no}: key_id must be non-zero"
                )));
            }
            if keys.contains_key(&id) {
                return Err(DataError::InvalidArgument(format!(
                    "encryption key file line {line_no}: duplicate key_id {id}"
                )));
            }
            let raw = hex::decode_array::<32>(rhs).map_err(|err| {
                DataError::InvalidArgument(format!(
                    "encryption key file line {line_no}: invalid 32-byte hex key for key_id {id}: {err}"
                ))
            })?;
            first_key_id.get_or_insert(id);
            keys.insert(id, MasterKey::new(raw));
        }

        let Some(first_id) = first_key_id else {
            return Err(DataError::InvalidArgument(
                "encryption key file contains no keys".into(),
            ));
        };
        let primary_key_id = explicit_primary.unwrap_or(first_id);
        Self::new(primary_key_id, keys)
    }

    /// Load a [`KeyRing`] from `path`, enforcing strict Unix permissions (`0600` or stricter, i.e.
    /// `(mode & 0o077) == 0`) so group- or world-readable key files are rejected fail-closed.
    pub fn load_from_file(path: &Path) -> Result<Self, DataError> {
        let meta = fs::metadata(path).map_err(|err| {
            DataError::Io(format!(
                "failed to stat encryption key file {}: {err}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(DataError::InvalidArgument(format!(
                "encryption key path {} is not a regular file",
                path.display()
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode();
            if (mode & 0o077) != 0 {
                return Err(DataError::InvalidArgument(format!(
                    "encryption key file {} has overly permissive mode {:04o}; expected 0600 or stricter",
                    path.display(),
                    mode & 0o7777
                )));
            }
        }

        let contents = fs::read_to_string(path).map_err(|err| {
            DataError::Io(format!(
                "failed to read encryption key file {}: {err}",
                path.display()
            ))
        })?;
        let parsed = Self::parse(&contents);
        let mut raw_buf = contents.into_bytes();
        zeroize_bytes(&mut raw_buf);
        parsed
    }

    /// Atomically hot-reload a [`KeyRing`] from `path` into `lock`.
    ///
    /// Invalid or unreadable replacement files return an error without disturbing the currently
    /// active [`KeyRing`]. Returns the newly active `primary_key_id` on success.
    pub fn reload_into(lock: &RwLock<Self>, path: &Path) -> Result<u32, DataError> {
        let next = Self::load_from_file(path)?;
        let primary = next.primary_key_id();
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        *guard = next;
        Ok(primary)
    }
}
