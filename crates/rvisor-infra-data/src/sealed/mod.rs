//! Durable at-rest envelope encryption (`RVSE` v1) and canonical secret records (`RVSR` v1)
//! for encrypted `Dict` objects (`OBJ_FLAG_ENCRYPTED`).

mod envelope;
mod keyring;
mod secret_record;
#[cfg(test)]
mod tests;

pub use envelope::{
    ENVELOPE_HEADER_LEN, ENVELOPE_MAGIC, ENVELOPE_NONCE_LEN, ENVELOPE_OVERHEAD, ENVELOPE_TAG_LEN,
    ENVELOPE_VERSION, envelope_key_id, rewrap, seal, unseal,
};
pub use keyring::{KeyRing, MasterKey};
pub use secret_record::{
    MAX_SECRET_ALLOW_HOSTS, MAX_SECRET_HOST_LEN, MAX_SECRET_ID_LEN, MAX_SECRET_NAME_LEN,
    MAX_SECRET_VALUE_LEN, SECRET_RECORD_MAGIC, SECRET_RECORD_VERSION, SECRET_SCOPE_BODY,
    SECRET_SCOPE_HEADERS, SecretMountMode, SecretRecord, SecretSubstitutionScope,
};

/// Domain-separation prefix for encrypted `Dict` entry AAD.
pub const ENTRY_AAD_DOMAIN: &[u8] = b"rvisor.sealed.dict.v1";

/// Build unambiguous, length-prefixed Additional Authenticated Data (AAD) binding an encrypted
/// `Dict` entry ciphertext to its exact `(namespace, object_name, key)` coordinates.
///
/// Format:
/// `b"rvisor.sealed.dict.v1" || u32_le(namespace.len()) || namespace || u32_le(object_name.len()) || object_name || u32_le(key.len()) || key`
///
/// Because every variable-length component is explicitly length-prefixed, ciphertext cannot be
/// transplanted across namespaces, objects, or keys (even across ambiguous concatenations like
/// `("a", "bc")` vs `("ab", "c")`).
pub fn build_entry_aad(namespace: &str, object_name: &str, key: &[u8]) -> Vec<u8> {
    let ns_bytes = namespace.as_bytes();
    let name_bytes = object_name.as_bytes();
    let ns_len = u32::try_from(ns_bytes.len()).expect("namespace length exceeds u32::MAX");
    let name_len = u32::try_from(name_bytes.len()).expect("object_name length exceeds u32::MAX");
    let key_len = u32::try_from(key.len()).expect("key length exceeds u32::MAX");

    let mut aad = Vec::with_capacity(
        ENTRY_AAD_DOMAIN.len() + 12 + ns_bytes.len() + name_bytes.len() + key.len(),
    );
    aad.extend_from_slice(ENTRY_AAD_DOMAIN);
    aad.extend_from_slice(&ns_len.to_le_bytes());
    aad.extend_from_slice(ns_bytes);
    aad.extend_from_slice(&name_len.to_le_bytes());
    aad.extend_from_slice(name_bytes);
    aad.extend_from_slice(&key_len.to_le_bytes());
    aad.extend_from_slice(key);
    aad
}

/// Overwrite sensitive byte buffers with zeros without using `unsafe`.
pub(crate) fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    std::hint::black_box(buf);
}
