#![forbid(unsafe_code)]

//! Acceptance tests for Package B0 (`rvisor-blob` v0).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 B0"]
fn b0_blob_id_keys_and_class_demarcation() {
    // Required behaviour:
    // Hash sample data and index payloads into BlobIds, verify Data vs Index
    // classes are encoded in BlobTag and reflected in deterministic class-prefixed
    // hex keys, and verify round-trip key formatting and parsing.
    unimplemented!("B0: implement BlobId digesting and class-prefixed hex key formatting");
}

#[test]
#[ignore = "acceptance: G1 B0"]
fn b0_local_directory_store_atomic_put_and_get() {
    // Required behaviour:
    // Using a fresh unique temporary directory (cleaned up on drop), store both
    // data and index blobs, read them back byte-for-byte, verify repeated puts
    // of identical content are idempotent, verify reading a missing BlobId
    // returns not-found, and verify writes use atomic temp-file + rename so no
    // temp files remain in the directory after put.
    unimplemented!("B0: implement atomic local-directory blob store");
}

#[test]
#[ignore = "acceptance: G1 B0"]
fn b0_index_envelope_roundtrip_and_reference_extraction() {
    // Required behaviour:
    // Encode an index-blob envelope containing format version, index kind
    // (including Manifest and Spec), reference count, multiple referenced BlobIds,
    // and an opaque payload. Decode it back and verify every referenced BlobId
    // can be enumerated from the envelope header alone without understanding
    // the payload.
    unimplemented!("B0: implement index-blob envelope encode, decode, and reference listing");
}

#[test]
#[ignore = "acceptance: G1 B0"]
fn b0_cold_boot_spec_is_index_blob_listing_image_ref() {
    // Required behaviour:
    // Store an image binary as a Data blob in a fresh temp directory, build a
    // cold-boot Spec index blob naming that image plus argv and env, store it,
    // read it back, and assert (1) its BlobId has BlobClass::Index, (2) its
    // envelope reference list explicitly contains the image BlobId, and
    // (3) decoding the spec recovers the image BlobId, argv, and env.
    unimplemented!("B0: implement cold-boot Spec index blob encoding and loading");
}

#[test]
#[ignore = "acceptance: G1 B0"]
fn b0_rejects_corrupt_or_truncated_index_envelope() {
    // Required behaviour:
    // Feed truncated headers, unsupported envelope versions, invalid kinds, and
    // reference counts larger than remaining bytes into the envelope decoder;
    // assert every case returns a clean Err without panicking.
    unimplemented!("B0: validate malformed index-blob envelopes cleanly");
}
