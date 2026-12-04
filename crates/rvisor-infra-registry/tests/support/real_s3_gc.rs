use rvisor_blob::{BlobClass, BlobError, BlobId, BlobTag, HashAlgorithm};
use rvisor_infra_registry::RegistryError;

pub fn synthetic_blob_id(index: u64) -> BlobId {
    let mut digest = [0u8; 32];
    // Deterministic hash-like spread across key space so prefix/hex keys look realistic.
    let mut s = index.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for chunk in digest.as_chunks_mut::<8>().0 {
        s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        *chunk = z.to_be_bytes();
    }
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        digest,
    )
}

/// Error text safe to print for a real account: no bucket, host, key id, account or request id.
pub fn scrub(e: &BlobError) -> String {
    match e {
        BlobError::HttpStatus { status, message } => {
            let code: String = message
                .rsplit('(')
                .next()
                .unwrap_or("")
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .take(64)
                .collect();
            format!("HTTP {status} {code}")
        }
        BlobError::Io(io) => format!("I/O error ({:?})", io.kind()),
        BlobError::NotFound(_) => "NotFound".into(),
        BlobError::VersionMismatch { .. } => "VersionMismatch".into(),
        BlobError::InvalidConfig(_) => "InvalidConfig (details withheld)".into(),
        _ => "BlobError (details withheld)".into(),
    }
}

pub fn scrub_registry(e: RegistryError) -> String {
    match e {
        RegistryError::Blob(b) => scrub(&b),
        other => format!("registry error: {other}"),
    }
}
