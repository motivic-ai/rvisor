use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rvisor_blob::{BlobStore, MemoryStore, hash_data, hash_index};

use crate::cache::CacheConfig;

use super::*;

#[test]
fn verify_blob_and_chunk_sha256_accept_valid_and_reject_tampered() {
    let payload = b"rvisor-p2p-seeder-verification-payload";
    let data_id = hash_data(payload);
    verify_blob_bytes(&data_id, payload).expect("valid data blob");

    let mut tampered = payload.to_vec();
    tampered[0] ^= 0xFF;
    assert!(matches!(
        verify_blob_bytes(&data_id, &tampered),
        Err(P2pError::DigestMismatch { expected, .. }) if expected == data_id
    ));

    let index_id = hash_index(payload);
    verify_blob_bytes(&index_id, payload).expect("valid index blob");
    assert!(matches!(
        verify_blob_bytes(&index_id, &tampered),
        Err(P2pError::DigestMismatch { expected, .. }) if expected == index_id
    ));

    let expected_sha = hex_decode_32(&sha256_hex(payload)).expect("valid sha256");
    verify_chunk_sha256(&expected_sha, payload).expect("valid chunk sha256");
    assert!(matches!(
        verify_chunk_sha256(&expected_sha, &tampered),
        Err(P2pError::ChunkDigestMismatch { expected, .. }) if expected == expected_sha
    ));
}

#[test]
fn memory_source_seeder_server_and_client_roundtrip() {
    let source = Arc::new(MemoryChunkSource::new());
    let payload = vec![0xABu8; 64 * 1024];
    let blob_id = hash_data(&payload);
    source.insert(blob_id, payload.clone());
    assert!(source.contains(&blob_id));
    assert_eq!(source.len(), 1);

    let server = ChunkSeederServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::clone(&source) as Arc<dyn ChunkSource>,
        ChunkSeederConfig::default(),
    )
    .expect("spawn seeder server");

    let client = ChunkSeederClient::new();
    let addr = server.local_addr().to_string();

    let got_blob = client.get_blob(&addr, blob_id).expect("get_blob");
    assert_eq!(got_blob, payload);

    let (chunk, total_len) = client
        .get_chunk(&addr, blob_id, 0, 4096, 8192)
        .expect("get_chunk");
    assert_eq!(total_len, payload.len() as u64);
    assert_eq!(chunk, payload[4096..4096 + 8192]);

    let missing = hash_data(b"not-present");
    assert!(matches!(
        client.get_blob(&addr, missing),
        Err(P2pError::NotFound(k)) if k == ChunkKey::whole_blob(missing)
    ));
    assert_eq!(server.requests_served(), 2);
    assert_eq!(server.bytes_served(), (payload.len() + 8192) as u64);
}

#[test]
fn seeder_client_rejects_corrupt_peer_bytes() {
    struct CorruptSource {
        bad_bytes: Vec<u8>,
    }
    impl ChunkSource for CorruptSource {
        fn read_blob(&self, _blob_id: &BlobId) -> Result<Option<Vec<u8>>, P2pError> {
            Ok(Some(self.bad_bytes.clone()))
        }
        fn read_chunk(
            &self,
            _blob_id: &BlobId,
            _offset: u64,
            _len: usize,
        ) -> Result<Option<(Vec<u8>, u64)>, P2pError> {
            Ok(Some((self.bad_bytes.clone(), self.bad_bytes.len() as u64)))
        }
    }

    let expected_id = hash_data(b"good-bytes");
    let server = ChunkSeederServer::spawn_until_stopped(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Arc::new(CorruptSource {
            bad_bytes: b"tampered-bytes".to_vec(),
        }),
        ChunkSeederConfig::default(),
    )
    .expect("spawn corrupt seeder");

    let client = ChunkSeederClient::new();
    let err = client
        .get_blob(&server.local_addr().to_string(), expected_id)
        .expect_err("must reject corrupt peer bytes");
    assert!(matches!(
        err,
        P2pError::DigestMismatch { expected, .. } if expected == expected_id
    ));
}

#[test]
fn pager_cache_chunk_source_never_triggers_upstream_fetch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let backing = Arc::new(MemoryStore::new());
    let payload = vec![0x55u8; 64 * 1024];
    let blob_id = hash_data(&payload);
    backing.put(&blob_id, &payload).expect("put backing");

    let cache = Arc::new(
        PagerCache::open(
            CacheConfig::new(tmp.path()),
            Arc::clone(&backing) as Arc<dyn crate::cache::PagerBlobStore>,
        )
        .expect("open PagerCache"),
    );
    let source = PagerCacheChunkSource::new(Arc::clone(&cache));

    // Uncached blob MUST return None and trigger zero upstream fetches.
    assert_eq!(source.read_blob(&blob_id).expect("read uncached"), None);
    assert_eq!(cache.stats().upstream_fetches, 0);

    // After prefetching into PagerCache, PagerCacheChunkSource serves it without upstream fetch.
    cache
        .prefetch_range(blob_id, 0, payload.len() as u64)
        .expect("prefetch");
    let fetches_after_prefetch = cache.stats().upstream_fetches;
    assert!(fetches_after_prefetch >= 1);

    let got = source
        .read_blob(&blob_id)
        .expect("read cached")
        .expect("blob present");
    assert_eq!(got, payload);
    assert_eq!(cache.stats().upstream_fetches, fetches_after_prefetch);
}
