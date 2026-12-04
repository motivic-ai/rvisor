//! A create request that names what to run (`image`, `argv`, `env`, `tty`) instead of a
//! `spec_digest`: the API composes the [`ColdBootSpec`] and stores it.

use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, BlobTag, ColdBootOptions, ColdBootSpec, HashAlgorithm,
    hash_index,
};
use rvisor_protocol::Digest;

use crate::json::JsonValue;

/// Wire magic bytes for `NetPolicySpec` (`"RVNP"`, Issue #1374).
pub const NET_POLICY_SPEC_MAGIC: [u8; 4] = *b"RVNP";
/// Supported wire format version for `NetPolicySpec` v1.
pub const NET_POLICY_SPEC_VERSION: u16 = 1;
/// Fixed header length for `NetPolicySpec` v1 (`4 magic + 2 version + 1 default_action + 1 flags + 2 cidr_count + 2 domain_count`).
pub const NET_POLICY_HEADER_LEN: usize = 12;
/// Maximum encoded byte length of `NetPolicySpec` v1 enforced at submit time (Issue #1374).
pub const MAX_NET_POLICY_SPEC_BYTES: usize = 8192;

/// Submit-time validation of `ColdBootOptions::net_policy` without linking
/// `rvisor-worker-switch` (Issue #1374): checks the 8192-byte cap, the 12-byte
/// header floor, the `"RVNP"` magic, and wire version `1`. The worker performs
/// full rule decoding and compilation at spawn.
pub(crate) fn validate_net_policy_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_NET_POLICY_SPEC_BYTES {
        return Err(format!(
            "`net_policy` length {} exceeds maximum {MAX_NET_POLICY_SPEC_BYTES} bytes",
            bytes.len()
        ));
    }
    if bytes.len() < NET_POLICY_HEADER_LEN {
        return Err(format!(
            "`net_policy` length {} is shorter than the {NET_POLICY_HEADER_LEN}-byte RVNP header",
            bytes.len()
        ));
    }
    if bytes[0..4] != NET_POLICY_SPEC_MAGIC {
        return Err("`net_policy` has invalid magic (expected `RVNP`)".to_owned());
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != NET_POLICY_SPEC_VERSION {
        return Err(format!(
            "unsupported `net_policy` version {version} (expected {NET_POLICY_SPEC_VERSION})"
        ));
    }
    Ok(())
}

/// Most entries accepted in each of `argv` and `env`.
pub const MAX_INLINE_SPEC_STRINGS: usize = 256;
/// Most bytes accepted over `argv` and `env` together (`KEY=VALUE` form for `env`).
pub const MAX_INLINE_SPEC_BYTES: usize = 64 * 1024;
/// Longest image alias name.
pub const MAX_IMAGE_ALIAS_LEN: usize = 128;

/// Where composed specs are written and which names stand for an image.
#[derive(Clone)]
pub struct SpecStore {
    store: Arc<dyn BlobStore>,
    aliases: BTreeMap<String, BlobId>,
}

impl SpecStore {
    pub fn new(store: Arc<dyn BlobStore>) -> Self {
        Self {
            store,
            aliases: BTreeMap::new(),
        }
    }

    /// Let `name` stand for `image` in a create request.
    pub fn with_image_alias(mut self, name: &str, image: BlobId) -> Result<Self, String> {
        let name_ok = !name.is_empty()
            && name.len() <= MAX_IMAGE_ALIAS_LEN
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:/-".contains(&b))
            && !looks_like_id(name);
        if !name_ok {
            return Err(format!(
                "invalid image alias name `{name}`: 1..={MAX_IMAGE_ALIAS_LEN} of [A-Za-z0-9._:/-], not 64 or 66 hex digits"
            ));
        }
        if self.aliases.insert(name.to_owned(), image).is_some() {
            return Err(format!("image alias `{name}` given twice"));
        }
        Ok(self)
    }

    pub fn image_alias_count(&self) -> usize {
        self.aliases.len()
    }

    pub(crate) fn blob_store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }

    pub(crate) fn resolve_alias(&self, name: &str) -> Option<BlobId> {
        self.aliases.get(name).copied()
    }
}

/// Parse `<name>=<66-hex blob id>` (the value of `--image-alias`).
pub fn parse_image_alias(raw: &str) -> Result<(&str, BlobId), String> {
    let (name, hex) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid image alias `{raw}`: expected `<name>=<blob id hex>`"))?;
    let image = parse_blob_id_hex(hex).ok_or_else(|| {
        format!("invalid image alias `{raw}`: blob id must be 66 hex digits (tag byte + digest)")
    })?;
    Ok((name, image))
}

/// Format a [`BlobId`]'s 33-byte wire encoding as 66 lowercase hex digits.
pub fn format_blob_id_hex(id: &BlobId) -> String {
    let mut out = String::with_capacity(2 * BlobId::WIRE_LEN);
    for b in id.to_bytes() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The hex form of a [`BlobId`]'s 33-byte wire encoding, as `rvisor-image` prints it.
pub fn parse_blob_id_hex(s: &str) -> Option<BlobId> {
    if s.len() != 2 * BlobId::WIRE_LEN || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut wire = [0u8; BlobId::WIRE_LEN];
    for (i, out) in wire.iter_mut().enumerate() {
        *out = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    let id = BlobId::from_bytes(wire);
    (id.tag.algorithm().is_ok() && !id.is_zero()).then_some(id)
}

pub(crate) fn looks_like_id(s: &str) -> bool {
    matches!(s.len(), 64 | 66) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The fields of a create request that name what to run.
#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct InlineSpec {
    pub(crate) image: Option<String>,
    pub(crate) argv: Vec<String>,
    pub(crate) env: Vec<String>,
    pub(crate) tty: bool,
    pub(crate) net_policy: Option<Vec<u8>>,
}

pub(crate) fn parse_argv_with(
    val: &JsonValue,
    field: &str,
    max_entries: usize,
) -> Result<Vec<String>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array of strings"))?;
    if items.len() > max_entries {
        return Err(format!(
            "`{field}` has {} entries, more than {max_entries}",
            items.len()
        ));
    }
    let argv = items
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
        .ok_or_else(|| format!("`{field}` must be an array of strings"))?;
    if argv.first().is_some_and(String::is_empty) {
        return Err(format!("`{field}[0]` must not be empty"));
    }
    if argv.iter().any(|a| a.contains('\0')) {
        return Err(format!("`{field}` must not contain NUL bytes"));
    }
    Ok(argv)
}

pub(crate) fn parse_argv(val: &JsonValue) -> Result<Vec<String>, String> {
    parse_argv_with(val, "argv", MAX_INLINE_SPEC_STRINGS)
}

/// `env` is an object of string values; the spec gets `KEY=VALUE` in key order.
pub(crate) fn parse_env(val: &JsonValue) -> Result<Vec<String>, String> {
    let obj = val
        .as_object()
        .ok_or("`env` must be an object of string values")?;
    if obj.len() > MAX_INLINE_SPEC_STRINGS {
        return Err(format!(
            "`env` has {} entries, more than {MAX_INLINE_SPEC_STRINGS}",
            obj.len()
        ));
    }
    obj.iter()
        .map(|(key, v)| {
            let value = v
                .as_str()
                .ok_or("`env` must be an object of string values")?;
            if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
                return Err(
                    "`env` names must be non-empty without `=`; no NUL bytes anywhere".to_owned(),
                );
            }
            Ok(format!("{key}={value}"))
        })
        .collect()
}

pub(crate) enum ComposeError {
    /// 400 `invalid_request`.
    Invalid(String),
    /// 400 `unknown_image`: not an alias, not a well-formed id, or not in the store.
    UnknownImage,
    /// 503 `spec_store_unavailable`.
    Store(BlobError),
}

/// A composed spec: its blob id and bytes, not yet written.
pub(crate) struct ComposedSpec {
    pub(crate) id: BlobId,
    bytes: Vec<u8>,
}

impl SpecStore {
    /// `raw_id_allowed` is false for a tenant key: a tenant names an image by alias, or by
    /// the 66-hex id of an image its own successful build produced (`allow_owned_id`).
    pub(crate) fn compose(
        &self,
        inline: InlineSpec,
        raw_id_allowed: bool,
        allow_owned_id: impl Fn(BlobId) -> bool,
    ) -> Result<ComposedSpec, ComposeError> {
        let total: usize = inline.argv.iter().chain(&inline.env).map(String::len).sum();
        if total > MAX_INLINE_SPEC_BYTES {
            return Err(ComposeError::Invalid(format!(
                "`argv` and `env` total {total} bytes, more than {MAX_INLINE_SPEC_BYTES}"
            )));
        }
        let name = inline.image.ok_or_else(|| {
            ComposeError::Invalid("`image` is required with `argv`, `env` or `tty`".into())
        })?;
        let image = if looks_like_id(&name) {
            if raw_id_allowed {
                parse_blob_id_hex(&name).ok_or_else(|| {
                    ComposeError::Invalid(
                        "`image` must be a 66-hex blob id (tag byte + digest, the `image_id` rvisor-image prints) or an image alias"
                            .into(),
                    )
                })?
            } else if let Some(id) = parse_blob_id_hex(&name).filter(|&id| allow_owned_id(id)) {
                id
            } else {
                return Err(ComposeError::Invalid(
                    "a tenant key names `image` by alias; a raw blob id needs the admin key".into(),
                ));
            }
        } else {
            *self.aliases.get(&name).ok_or(ComposeError::UnknownImage)?
        };
        if self
            .store
            .head(&image)
            .map_err(ComposeError::Store)?
            .is_none()
        {
            return Err(ComposeError::UnknownImage);
        }
        if let Some(ref policy) = inline.net_policy {
            validate_net_policy_header(policy).map_err(ComposeError::Invalid)?;
        }
        let bytes = ColdBootSpec {
            image,
            argv: inline.argv,
            env: inline.env,
            tty: inline.tty,
            options: ColdBootOptions {
                net_policy: inline.net_policy,
                ..Default::default()
            },
        }
        .encode()
        .map_err(|e| ComposeError::Invalid(e.to_string()))?;
        Ok(ComposedSpec {
            id: hash_index(&bytes),
            bytes,
        })
    }

    /// Load and decode a stored [`ColdBootSpec`] by digest, returning `Ok(None)` when the
    /// blob is not present in this store (e.g. remote-only store or synthetic test digest).
    pub(crate) fn load_spec(&self, digest: Digest) -> Result<Option<ColdBootSpec>, ComposeError> {
        let id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            digest,
        );
        match self.store.get(&id) {
            Ok(bytes) => ColdBootSpec::decode(&bytes)
                .map(Some)
                .map_err(|e| ComposeError::Invalid(format!("invalid cold_boot_spec: {e}"))),
            Err(BlobError::NotFound(_)) => Ok(None),
            Err(err) => Err(ComposeError::Store(err)),
        }
    }

    /// If `digest` resolves to a stored [`ColdBootSpec`], validate its `options.net_policy`
    /// header (bound, magic, version) at submit time (Issue #1374).
    pub(crate) fn validate_stored_net_policy(
        &self,
        digest: Digest,
    ) -> Result<Option<ColdBootSpec>, ComposeError> {
        let Some(spec) = self.load_spec(digest)? else {
            return Ok(None);
        };
        if let Some(ref policy) = spec.options.net_policy {
            validate_net_policy_header(policy).map_err(ComposeError::Invalid)?;
        }
        Ok(Some(spec))
    }

    /// Compose a new [`ColdBootSpec`] identical to `spec` with `options.net_policy` set to
    /// `policy` (validated first), for inheriting a parent's egress policy on clone/resume.
    pub(crate) fn with_net_policy(
        &self,
        spec: &ColdBootSpec,
        policy: Vec<u8>,
    ) -> Result<ComposedSpec, ComposeError> {
        validate_net_policy_header(&policy).map_err(ComposeError::Invalid)?;
        let mut cloned = spec.clone();
        cloned.options.net_policy = Some(policy);
        let bytes = cloned
            .encode()
            .map_err(|e| ComposeError::Invalid(e.to_string()))?;
        Ok(ComposedSpec {
            id: hash_index(&bytes),
            bytes,
        })
    }

    /// Write the spec unless the store already holds exactly these bytes (a file torn by a
    /// host crash is rewritten).
    pub(crate) fn put(&self, spec: &ComposedSpec) -> Result<(), BlobError> {
        match self.store.get(&spec.id) {
            Ok(stored) if stored == spec.bytes => Ok(()),
            Ok(_) | Err(BlobError::NotFound(_)) => self.store.put(&spec.id, &spec.bytes).map(drop),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_policy(len: usize) -> Vec<u8> {
        assert!(len >= NET_POLICY_HEADER_LEN);
        let mut bytes = vec![0u8; len];
        bytes[0..4].copy_from_slice(&NET_POLICY_SPEC_MAGIC);
        bytes[4..6].copy_from_slice(&NET_POLICY_SPEC_VERSION.to_le_bytes());
        bytes
    }

    #[test]
    fn validate_net_policy_header_enforces_size_magic_and_version() {
        assert!(validate_net_policy_header(&valid_policy(NET_POLICY_HEADER_LEN)).is_ok());
        assert!(validate_net_policy_header(&valid_policy(MAX_NET_POLICY_SPEC_BYTES)).is_ok());

        let too_long = valid_policy(MAX_NET_POLICY_SPEC_BYTES + 1);
        assert!(
            validate_net_policy_header(&too_long)
                .unwrap_err()
                .contains("exceeds maximum")
        );

        let too_short = valid_policy(NET_POLICY_HEADER_LEN)[..NET_POLICY_HEADER_LEN - 1].to_vec();
        assert!(
            validate_net_policy_header(&too_short)
                .unwrap_err()
                .contains("shorter than")
        );

        let mut bad_magic = valid_policy(NET_POLICY_HEADER_LEN);
        bad_magic[0..4].copy_from_slice(b"BAD!");
        assert!(
            validate_net_policy_header(&bad_magic)
                .unwrap_err()
                .contains("invalid magic")
        );

        for bad_ver in [0u16, 2u16, u16::MAX] {
            let mut bytes = valid_policy(NET_POLICY_HEADER_LEN);
            bytes[4..6].copy_from_slice(&bad_ver.to_le_bytes());
            assert!(
                validate_net_policy_header(&bytes)
                    .unwrap_err()
                    .contains("unsupported `net_policy` version")
            );
        }
    }
}
