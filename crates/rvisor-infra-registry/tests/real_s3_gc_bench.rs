#![forbid(unsafe_code)]

//! Unit regression test for real-S3 GC benchmark error scrubbing.
//!
//! The Docker/AWS S3 GC benchmarks live in `benches/real_s3_gc_bench.rs`:
//! ```sh
//! cargo bench -p rvisor-infra-registry --bench real_s3_gc_bench
//! ```

#[allow(dead_code)]
#[path = "support/real_s3_gc.rs"]
mod real_s3_gc;

use real_s3_gc::{scrub, scrub_registry, synthetic_blob_id};
use rvisor_blob::BlobError;
use rvisor_infra_registry::RegistryError;

#[test]
fn scrubbed_errors_carry_no_account_details() {
    let canary = "LeakCanary";
    let errors = [
        BlobError::HttpStatus {
            status: 403,
            message: format!("Forbidden (SignatureDoesNotMatch) {canary}"),
        },
        BlobError::HttpStatus {
            status: 301,
            message: format!("{canary}.s3.amazonaws.com (PermanentRedirect <{canary}>)"),
        },
        BlobError::Io(std::io::Error::other(format!("no host {canary}"))),
        BlobError::InvalidConfig(canary.into()),
        BlobError::InvalidFormat(canary.into()),
        BlobError::Unauthorized(canary.into()),
        BlobError::DurabilityNotMet(canary.into()),
        BlobError::ExternalNotFound {
            bucket: canary.into(),
            key: canary.into(),
        },
        BlobError::VersionMismatch {
            id: synthetic_blob_id(0),
            expected: canary.into(),
            actual: Some(canary.into()),
        },
    ];
    assert_eq!(scrub(&errors[0]), "HTTP 403 SignatureDoesNotMatch");
    assert_eq!(scrub(&errors[1]), "HTTP 301 PermanentRedirect");
    for e in errors {
        assert!(!scrub(&e).contains(canary), "{}", scrub(&e));
        let text = scrub_registry(RegistryError::Blob(e));
        assert!(!text.contains(canary), "{text}");
    }
}
