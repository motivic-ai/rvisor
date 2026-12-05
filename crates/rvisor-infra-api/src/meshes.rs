//! Durable tenant-scoped mesh ID registry for `rvisor-infra-api` (`#1479`).
//!
//! Issues stable high-bit mesh IDs (`MESH_ID_BIT | seq`, `seq >= 1`) scoped to a
//! single tenant, persists them atomically across API restarts, and resolves
//! mesh names / explicit mesh IDs on sandbox create with strict tenant isolation.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::RwLock;

use rvisor_protocol::{MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, ProjectId, canonical_mesh_ids};

/// Maximum byte length of a tenant-scoped mesh name.
pub const MAX_MESH_NAME_LEN: usize = 63;

const MESH_STORE_MAGIC: [u8; 4] = *b"RVMS";
const MESH_STORE_VERSION: u16 = 1;

/// Record of a durable tenant-scoped mesh.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MeshRecord {
    pub mesh_id: u64,
    pub tenant_id: ProjectId,
    pub name: String,
    pub created_unix_ms: u64,
}

/// Errors returned by [`MeshStore`] operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MeshStoreError {
    InvalidName(String),
    InvalidMeshId(String),
    TooManyMeshes { count: usize, max: usize },
    Forbidden(String),
    Io(String),
}

impl fmt::Display for MeshStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(msg) => write!(f, "invalid mesh name: {msg}"),
            Self::InvalidMeshId(msg) => write!(f, "invalid mesh_id: {msg}"),
            Self::TooManyMeshes { count, max } => {
                write!(f, "too many mesh memberships ({count} > {max})")
            }
            Self::Forbidden(msg) => write!(f, "mesh access forbidden: {msg}"),
            Self::Io(msg) => write!(f, "mesh store persistence error: {msg}"),
        }
    }
}

impl std::error::Error for MeshStoreError {}

/// Validate a mesh name: 1..=63 ASCII `[a-z0-9-]`, neither starting nor ending with `'-'`.
pub fn is_valid_mesh_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_MESH_NAME_LEN {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[derive(Default)]
struct MeshStoreInner {
    next_seq: u64,
    by_id: HashMap<u64, MeshRecord>,
    by_tenant_name: HashMap<(ProjectId, String), u64>,
}

/// Durable, thread-safe, tenant-scoped mesh ID registry (`#1479`).
pub struct MeshStore {
    inner: RwLock<MeshStoreInner>,
    persist_path: Option<PathBuf>,
}

impl Default for MeshStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl MeshStore {
    /// Create an in-memory mesh store (used in tests or when no state dir is configured).
    pub fn in_memory() -> Self {
        Self {
            inner: RwLock::new(MeshStoreInner {
                next_seq: 1,
                by_id: HashMap::new(),
                by_tenant_name: HashMap::new(),
            }),
            persist_path: None,
        }
    }

    /// Open (or create) a durably persisted mesh store at `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, MeshStoreError> {
        let path = path.into();
        let mut inner = MeshStoreInner {
            next_seq: 1,
            by_id: HashMap::new(),
            by_tenant_name: HashMap::new(),
        };
        if path.exists() {
            let bytes = fs::read(&path).map_err(|e| MeshStoreError::Io(e.to_string()))?;
            inner = decode_mesh_store(&bytes)?;
        }
        Ok(Self {
            inner: RwLock::new(inner),
            persist_path: Some(path),
        })
    }

    /// Create a mesh for `(tenant_id, name)` or return the existing durable [`MeshRecord`].
    pub fn create_or_get(
        &self,
        tenant_id: ProjectId,
        name: &str,
        now_unix_ms: u64,
    ) -> Result<MeshRecord, MeshStoreError> {
        if !is_valid_mesh_name(name) {
            return Err(MeshStoreError::InvalidName(format!(
                "`{name}` must be 1..={MAX_MESH_NAME_LEN} lowercase alphanumeric or hyphen chars"
            )));
        }
        // Fast read path for existing meshes.
        {
            let inner = self
                .inner
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            if let Some(&mesh_id) = inner.by_tenant_name.get(&(tenant_id, name.to_owned()))
                && let Some(rec) = inner.by_id.get(&mesh_id)
            {
                return Ok(rec.clone());
            }
        }

        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(&mesh_id) = inner.by_tenant_name.get(&(tenant_id, name.to_owned()))
            && let Some(rec) = inner.by_id.get(&mesh_id)
        {
            return Ok(rec.clone());
        }

        let seq = inner.next_seq.max(1);
        let mesh_id = MESH_ID_BIT | (seq & !MESH_ID_BIT);
        inner.next_seq = seq.saturating_add(1);
        let rec = MeshRecord {
            mesh_id,
            tenant_id,
            name: name.to_owned(),
            created_unix_ms: now_unix_ms,
        };
        inner.by_id.insert(mesh_id, rec.clone());
        inner
            .by_tenant_name
            .insert((tenant_id, name.to_owned()), mesh_id);
        self.persist_locked(&inner)?;
        Ok(rec)
    }

    /// Look up a mesh by `mesh_id`, enforcing tenant isolation.
    pub fn get_by_id(&self, tenant_id: ProjectId, mesh_id: u64) -> Option<MeshRecord> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        inner
            .by_id
            .get(&mesh_id)
            .filter(|rec| rec.tenant_id == tenant_id)
            .cloned()
    }

    /// Look up a mesh by `(tenant_id, name)`.
    pub fn get_by_name(&self, tenant_id: ProjectId, name: &str) -> Option<MeshRecord> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let &mesh_id = inner.by_tenant_name.get(&(tenant_id, name.to_owned()))?;
        inner.by_id.get(&mesh_id).cloned()
    }

    /// List all meshes belonging to `tenant_id` in ascending `mesh_id` order.
    pub fn list(&self, tenant_id: ProjectId) -> Vec<MeshRecord> {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut out: Vec<MeshRecord> = inner
            .by_id
            .values()
            .filter(|rec| rec.tenant_id == tenant_id)
            .cloned()
            .collect();
        out.sort_unstable_by_key(|r| r.mesh_id);
        out
    }

    /// Delete a tenant-owned mesh by `mesh_id`. Returns `true` if removed.
    pub fn delete(&self, tenant_id: ProjectId, mesh_id: u64) -> Result<bool, MeshStoreError> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(existing) = inner.by_id.get(&mesh_id) else {
            return Ok(false);
        };
        if existing.tenant_id != tenant_id {
            return Err(MeshStoreError::Forbidden(format!(
                "mesh {mesh_id} does not belong to tenant {tenant_id}"
            )));
        }
        let removed = inner.by_id.remove(&mesh_id).unwrap();
        inner
            .by_tenant_name
            .remove(&(removed.tenant_id, removed.name));
        self.persist_locked(&inner)?;
        Ok(true)
    }

    /// Resolve mesh names and explicit mesh IDs on a sandbox create into canonical
    /// `[u64; MAX_MESH_MEMBERSHIPS]`.
    ///
    /// Zero-lock, zero-allocation fast path when both inputs are empty.
    pub fn resolve_create_meshes(
        &self,
        tenant_id: ProjectId,
        mesh_names: &[String],
        explicit_mesh_ids: &[u64],
        now_unix_ms: u64,
    ) -> Result<[u64; MAX_MESH_MEMBERSHIPS], MeshStoreError> {
        if mesh_names.is_empty() && explicit_mesh_ids.is_empty() {
            return Ok([0; MAX_MESH_MEMBERSHIPS]);
        }

        let mut ids = Vec::with_capacity(mesh_names.len() + explicit_mesh_ids.len());
        for name in mesh_names {
            let rec = self.create_or_get(tenant_id, name, now_unix_ms)?;
            ids.push(rec.mesh_id);
        }

        if !explicit_mesh_ids.is_empty() {
            let inner = self
                .inner
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            for &mesh_id in explicit_mesh_ids {
                if (mesh_id & MESH_ID_BIT) == 0 {
                    return Err(MeshStoreError::InvalidMeshId(format!(
                        "mesh_id {mesh_id} must have bit 63 (MESH_ID_BIT) set"
                    )));
                }
                let Some(rec) = inner.by_id.get(&mesh_id) else {
                    return Err(MeshStoreError::InvalidMeshId(format!(
                        "unknown mesh_id {mesh_id}"
                    )));
                };
                if rec.tenant_id != tenant_id {
                    return Err(MeshStoreError::Forbidden(format!(
                        "mesh_id {mesh_id} belongs to another tenant"
                    )));
                }
                ids.push(mesh_id);
            }
        }

        canonical_mesh_ids(&ids).map_err(|_| MeshStoreError::TooManyMeshes {
            count: ids.len(),
            max: MAX_MESH_MEMBERSHIPS,
        })
    }

    fn persist_locked(&self, inner: &MeshStoreInner) -> Result<(), MeshStoreError> {
        let Some(ref path) = self.persist_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| MeshStoreError::Io(e.to_string()))?;
        }
        let encoded = encode_mesh_store(inner);
        let tmp_path = path.with_extension("tmp");
        {
            let mut f = File::create(&tmp_path).map_err(|e| MeshStoreError::Io(e.to_string()))?;
            f.write_all(&encoded)
                .map_err(|e| MeshStoreError::Io(e.to_string()))?;
            f.sync_all()
                .map_err(|e| MeshStoreError::Io(e.to_string()))?;
        }
        fs::rename(&tmp_path, path).map_err(|e| MeshStoreError::Io(e.to_string()))?;
        Ok(())
    }
}

fn encode_mesh_store(inner: &MeshStoreInner) -> Vec<u8> {
    let mut records: Vec<&MeshRecord> = inner.by_id.values().collect();
    records.sort_unstable_by_key(|r| r.mesh_id);
    let mut out = Vec::with_capacity(22 + records.len() * 40);
    out.extend_from_slice(&MESH_STORE_MAGIC);
    out.extend_from_slice(&MESH_STORE_VERSION.to_le_bytes());
    out.extend_from_slice(&inner.next_seq.to_le_bytes());
    out.extend_from_slice(&(records.len() as u64).to_le_bytes());
    for rec in records {
        out.extend_from_slice(&rec.mesh_id.to_le_bytes());
        out.extend_from_slice(&rec.tenant_id.to_le_bytes());
        out.extend_from_slice(&rec.created_unix_ms.to_le_bytes());
        let name_bytes = rec.name.as_bytes();
        out.push(name_bytes.len() as u8);
        out.extend_from_slice(name_bytes);
    }
    out
}

fn decode_mesh_store(bytes: &[u8]) -> Result<MeshStoreInner, MeshStoreError> {
    if bytes.len() < 22 {
        return Err(MeshStoreError::Io("mesh store file truncated".into()));
    }
    if bytes[0..4] != MESH_STORE_MAGIC {
        return Err(MeshStoreError::Io("invalid mesh store magic".into()));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != MESH_STORE_VERSION {
        return Err(MeshStoreError::Io(format!(
            "unsupported mesh store version {version}"
        )));
    }
    let next_seq = u64::from_le_bytes(bytes[6..14].try_into().unwrap());
    let count = u64::from_le_bytes(bytes[14..22].try_into().unwrap()) as usize;
    let mut pos = 22;
    let mut by_id = HashMap::with_capacity(count.min(4096));
    let mut by_tenant_name = HashMap::with_capacity(count.min(4096));
    for _ in 0..count {
        if bytes.len() - pos < 25 {
            return Err(MeshStoreError::Io("mesh store record truncated".into()));
        }
        let mesh_id = u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
        let tenant_id = u64::from_le_bytes(bytes[pos + 8..pos + 16].try_into().unwrap());
        let created_unix_ms = u64::from_le_bytes(bytes[pos + 16..pos + 24].try_into().unwrap());
        let name_len = usize::from(bytes[pos + 24]);
        pos += 25;
        if bytes.len() - pos < name_len {
            return Err(MeshStoreError::Io("mesh store name truncated".into()));
        }
        let name = std::str::from_utf8(&bytes[pos..pos + name_len])
            .map_err(|_| MeshStoreError::Io("invalid UTF-8 in mesh store".into()))?
            .to_owned();
        pos += name_len;
        let rec = MeshRecord {
            mesh_id,
            tenant_id,
            name: name.clone(),
            created_unix_ms,
        };
        by_id.insert(mesh_id, rec);
        by_tenant_name.insert((tenant_id, name), mesh_id);
    }
    if pos != bytes.len() {
        return Err(MeshStoreError::Io(format!(
            "mesh store has {} trailing bytes",
            bytes.len() - pos
        )));
    }
    Ok(MeshStoreInner {
        next_seq: next_seq.max(1),
        by_id,
        by_tenant_name,
    })
}

#[cfg(test)]
#[path = "meshes_test.rs"]
mod tests;
