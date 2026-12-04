//! Canonical `RVSR` v1 binary codec for tenant secret entries (`#2896`) stored inside an
//! encrypted `Dict`.

use std::fmt;

use super::zeroize_bytes;
use crate::error::DataError;
use crate::proto::{BinReader, BinWriter};

/// Magic header for `rvisor` secret records (`RVSR`).
pub const SECRET_RECORD_MAGIC: [u8; 4] = *b"RVSR";

/// Current canonical secret record encoding version.
pub const SECRET_RECORD_VERSION: u16 = 1;

/// Substitution scope bitmask: substitute secret placeholder in outbound HTTP headers.
pub const SECRET_SCOPE_HEADERS: u8 = 0x01;

/// Substitution scope bitmask: substitute secret placeholder in outbound HTTP bodies.
pub const SECRET_SCOPE_BODY: u8 = 0x02;

const KNOWN_SECRET_SCOPE_MASK: u8 = SECRET_SCOPE_HEADERS | SECRET_SCOPE_BODY;

/// Maximum UTF-8 byte length of `SecretRecord::secret_id`.
pub const MAX_SECRET_ID_LEN: usize = 256;

/// Maximum UTF-8 byte length of `SecretRecord::name`.
pub const MAX_SECRET_NAME_LEN: usize = 256;

/// Maximum number of host allowlist entries in `SecretRecord::allow_hosts`.
pub const MAX_SECRET_ALLOW_HOSTS: usize = 256;

/// Maximum UTF-8 byte length of each host entry in `SecretRecord::allow_hosts`.
pub const MAX_SECRET_HOST_LEN: usize = 512;

/// Maximum byte length of `SecretRecord::value` (1 MiB).
pub const MAX_SECRET_VALUE_LEN: usize = 1024 * 1024;

/// How a tenant secret is delivered to a sandbox.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SecretMountMode {
    /// Outbound egress proxy substitution (guest never sees raw secret value).
    Egress = 1,
    /// Injected as a sandbox environment variable.
    Env = 2,
}

impl SecretMountMode {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Egress),
            2 => Some(Self::Env),
            _ => None,
        }
    }
}

/// Outbound HTTP substitution scope flags for `SecretMountMode::Egress`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct SecretSubstitutionScope {
    pub headers: bool,
    pub body: bool,
}

impl SecretSubstitutionScope {
    /// Encode as a wire bitmask (`SECRET_SCOPE_HEADERS | SECRET_SCOPE_BODY`).
    pub const fn to_bits(self) -> u8 {
        let mut bits = 0u8;
        if self.headers {
            bits |= SECRET_SCOPE_HEADERS;
        }
        if self.body {
            bits |= SECRET_SCOPE_BODY;
        }
        bits
    }

    /// Decode from a wire bitmask, rejecting any unknown bits.
    pub fn from_bits(bits: u8) -> Result<Self, DataError> {
        if (bits & !KNOWN_SECRET_SCOPE_MASK) != 0 {
            return Err(DataError::InvalidFrame(format!(
                "unknown secret substitution scope bits: {bits:#04x}"
            )));
        }
        Ok(Self {
            headers: (bits & SECRET_SCOPE_HEADERS) != 0,
            body: (bits & SECRET_SCOPE_BODY) != 0,
        })
    }
}

/// Canonical tenant secret entry stored inside an encrypted `Dict` (`#2896`).
///
/// The plaintext `value` is redacted in [`fmt::Debug`] and zeroized on [`Drop`].
#[derive(Clone, Eq, PartialEq)]
pub struct SecretRecord {
    pub secret_id: String,
    pub tenant_id: u64,
    pub name: String,
    pub mode: SecretMountMode,
    pub allow_hosts: Vec<String>,
    pub substitute_headers: bool,
    pub substitute_body: bool,
    pub value: Vec<u8>,
    pub version: u64,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl fmt::Debug for SecretRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRecord")
            .field("secret_id", &self.secret_id)
            .field("tenant_id", &self.tenant_id)
            .field("name", &self.name)
            .field("mode", &self.mode)
            .field("allow_hosts", &self.allow_hosts)
            .field("substitute_headers", &self.substitute_headers)
            .field("substitute_body", &self.substitute_body)
            .field(
                "value",
                &format_args!("<REDACTED {} bytes>", self.value.len()),
            )
            .field("version", &self.version)
            .field("created_at_unix_ms", &self.created_at_unix_ms)
            .field("updated_at_unix_ms", &self.updated_at_unix_ms)
            .finish()
    }
}

impl Drop for SecretRecord {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.value);
    }
}

impl SecretRecord {
    /// Return the [`SecretSubstitutionScope`] corresponding to `substitute_headers` /
    /// `substitute_body`.
    pub const fn substitution_scope(&self) -> SecretSubstitutionScope {
        SecretSubstitutionScope {
            headers: self.substitute_headers,
            body: self.substitute_body,
        }
    }

    /// Validate all structural invariants of this record.
    pub fn validate(&self) -> Result<(), DataError> {
        if self.secret_id.is_empty() || self.secret_id.len() > MAX_SECRET_ID_LEN {
            return Err(DataError::InvalidArgument(format!(
                "secret_id length {} must be in 1..={MAX_SECRET_ID_LEN}",
                self.secret_id.len()
            )));
        }
        if self.name.is_empty() || self.name.len() > MAX_SECRET_NAME_LEN {
            return Err(DataError::InvalidArgument(format!(
                "secret name length {} must be in 1..={MAX_SECRET_NAME_LEN}",
                self.name.len()
            )));
        }
        if self.value.len() > MAX_SECRET_VALUE_LEN {
            return Err(DataError::InvalidArgument(format!(
                "secret value length {} exceeds maximum {MAX_SECRET_VALUE_LEN}",
                self.value.len()
            )));
        }
        match self.mode {
            SecretMountMode::Egress => {
                if self.allow_hosts.is_empty() {
                    return Err(DataError::InvalidArgument(
                        "egress secrets require at least one allow_hosts entry".into(),
                    ));
                }
                if self.allow_hosts.len() > MAX_SECRET_ALLOW_HOSTS {
                    return Err(DataError::InvalidArgument(format!(
                        "allow_hosts count {} exceeds maximum {MAX_SECRET_ALLOW_HOSTS}",
                        self.allow_hosts.len()
                    )));
                }
                for host in &self.allow_hosts {
                    if host.is_empty() || host.len() > MAX_SECRET_HOST_LEN {
                        return Err(DataError::InvalidArgument(format!(
                            "allow_hosts entry length {} must be in 1..={MAX_SECRET_HOST_LEN}",
                            host.len()
                        )));
                    }
                }
            }
            SecretMountMode::Env => {
                if !self.allow_hosts.is_empty() {
                    return Err(DataError::InvalidArgument(
                        "env secrets must have an empty allow_hosts list".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Encode this record into the canonical `RVSR` v1 binary representation.
    pub fn encode(&self) -> Result<Vec<u8>, DataError> {
        self.validate()?;

        let est = 48
            + self.secret_id.len()
            + self.name.len()
            + self.allow_hosts.iter().map(|h| 4 + h.len()).sum::<usize>()
            + self.value.len();
        let mut w = BinWriter::with_capacity(est);
        w.write_raw(&SECRET_RECORD_MAGIC);
        w.write_u16(SECRET_RECORD_VERSION);
        w.write_str(&self.secret_id);
        w.write_u64(self.tenant_id);
        w.write_str(&self.name);
        w.write_u8(self.mode as u8);
        w.write_u8(self.substitution_scope().to_bits());
        w.write_u32(self.allow_hosts.len() as u32);
        for host in &self.allow_hosts {
            w.write_str(host);
        }
        w.write_bytes(&self.value);
        w.write_u64(self.version);
        w.write_u64(self.created_at_unix_ms);
        w.write_u64(self.updated_at_unix_ms);
        Ok(w.into_vec())
    }

    /// Decode a canonical `RVSR` v1 binary record, rejecting bad magic, unsupported versions,
    /// invalid UTF-8, unknown enum/scope tags, out-of-bounds lengths, and trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, DataError> {
        let mut r = BinReader::new(bytes);
        let magic = [r.read_u8()?, r.read_u8()?, r.read_u8()?, r.read_u8()?];
        if magic != SECRET_RECORD_MAGIC {
            return Err(DataError::InvalidFrame(
                "secret record has invalid magic header".into(),
            ));
        }
        let version = r.read_u16()?;
        if version != SECRET_RECORD_VERSION {
            return Err(DataError::InvalidFrame(format!(
                "unsupported secret record version {version} (expected {SECRET_RECORD_VERSION})"
            )));
        }
        let secret_id = r.read_string()?;
        if secret_id.is_empty() || secret_id.len() > MAX_SECRET_ID_LEN {
            return Err(DataError::InvalidFrame(format!(
                "secret_id length {} out of bounds",
                secret_id.len()
            )));
        }
        let tenant_id = r.read_u64()?;
        let name = r.read_string()?;
        if name.is_empty() || name.len() > MAX_SECRET_NAME_LEN {
            return Err(DataError::InvalidFrame(format!(
                "secret name length {} out of bounds",
                name.len()
            )));
        }
        let mode_raw = r.read_u8()?;
        let mode = SecretMountMode::from_u8(mode_raw).ok_or_else(|| {
            DataError::InvalidFrame(format!("unknown secret mount mode {mode_raw}"))
        })?;
        let scope = SecretSubstitutionScope::from_bits(r.read_u8()?)?;
        let host_count = r.read_checked_count(4)?;
        if host_count > MAX_SECRET_ALLOW_HOSTS {
            return Err(DataError::InvalidFrame(format!(
                "allow_hosts count {host_count} exceeds maximum {MAX_SECRET_ALLOW_HOSTS}"
            )));
        }
        let mut allow_hosts = Vec::with_capacity(host_count);
        for _ in 0..host_count {
            let host = r.read_string()?;
            if host.is_empty() || host.len() > MAX_SECRET_HOST_LEN {
                return Err(DataError::InvalidFrame(format!(
                    "allow_hosts entry length {} out of bounds",
                    host.len()
                )));
            }
            allow_hosts.push(host);
        }
        let value = r.read_bytes_vec()?;
        if value.len() > MAX_SECRET_VALUE_LEN {
            return Err(DataError::InvalidFrame(format!(
                "secret value length {} exceeds maximum {MAX_SECRET_VALUE_LEN}",
                value.len()
            )));
        }
        let record_version = r.read_u64()?;
        let created_at_unix_ms = r.read_u64()?;
        let updated_at_unix_ms = r.read_u64()?;
        r.finish()?;

        let record = Self {
            secret_id,
            tenant_id,
            name,
            mode,
            allow_hosts,
            substitute_headers: scope.headers,
            substitute_body: scope.body,
            value,
            version: record_version,
            created_at_unix_ms,
            updated_at_unix_ms,
        };
        record.validate()?;
        Ok(record)
    }
}
