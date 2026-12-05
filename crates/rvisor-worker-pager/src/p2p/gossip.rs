//! Ephemeral local-AZ gossip membership and compact Bloom-filter chunk digest exchange.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_common::bin::{BinReader, BinWriter};

use super::proto::MAX_P2P_FRAME_BYTES;
use super::{ChunkKey, ChunkPeerPlan, P2pError, P2pMetrics, PeerEndpoint};

/// Default Bloom filter sizing (`10 bits/chunk` gives ~0.8% false-positive rate with `k = 7`).
pub const DEFAULT_BLOOM_BITS_PER_CHUNK: usize = 10;

/// Default number of double-hash probes per [`ChunkBloomFilter`] lookup.
pub const DEFAULT_BLOOM_NUM_HASHES: u8 = 7;

/// Minimum bit width of a [`ChunkBloomFilter`].
const MIN_BLOOM_BITS: usize = 64;

/// Maximum encoded Bloom filter size in bytes (1 MiB).
const MAX_BLOOM_BYTES: usize = 1024 * 1024;

/// Compact deterministic double-hashed Bloom filter indexing [`ChunkKey`] presence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChunkBloomFilter {
    num_bits: usize,
    num_hashes: u8,
    bits: Vec<u8>,
}

impl ChunkBloomFilter {
    /// Construct a new empty [`ChunkBloomFilter`] sized for `expected_chunks`.
    pub fn new(expected_chunks: usize, bits_per_chunk: usize, num_hashes: u8) -> Self {
        let raw_bits = expected_chunks
            .max(1)
            .saturating_mul(bits_per_chunk.max(1))
            .max(MIN_BLOOM_BITS);
        let num_bytes = raw_bits.div_ceil(8).min(MAX_BLOOM_BYTES);
        let num_bits = num_bytes * 8;
        Self {
            num_bits,
            num_hashes: num_hashes.max(1),
            bits: vec![0u8; num_bytes],
        }
    }

    /// Construct a [`ChunkBloomFilter`] with default sizing (`10 bits/chunk`, `7` hashes).
    pub fn with_defaults(expected_chunks: usize) -> Self {
        Self::new(
            expected_chunks,
            DEFAULT_BLOOM_BITS_PER_CHUNK,
            DEFAULT_BLOOM_NUM_HASHES,
        )
    }

    /// Insert `key` into the Bloom filter.
    pub fn insert(&mut self, key: &ChunkKey) {
        let (h1, h2) = double_hash(key);
        let m = self.num_bits as u64;
        for i in 0..u64::from(self.num_hashes) {
            let bit_idx = (h1.wrapping_add(i.wrapping_mul(h2)) % m) as usize;
            self.bits[bit_idx >> 3] |= 1u8 << (bit_idx & 7);
        }
    }

    /// Return `true` if `key` may be present in the set (`false` guarantees absence).
    pub fn may_contain(&self, key: &ChunkKey) -> bool {
        let (h1, h2) = double_hash(key);
        let m = self.num_bits as u64;
        for i in 0..u64::from(self.num_hashes) {
            let bit_idx = (h1.wrapping_add(i.wrapping_mul(h2)) % m) as usize;
            if (self.bits[bit_idx >> 3] & (1u8 << (bit_idx & 7))) == 0 {
                return false;
            }
        }
        true
    }

    /// Return the underlying bitset size in bytes.
    pub fn byte_len(&self) -> usize {
        self.bits.len()
    }

    /// Return the configured bit width.
    pub fn num_bits(&self) -> usize {
        self.num_bits
    }

    /// Return the number of hash probes.
    pub fn num_hashes(&self) -> u8 {
        self.num_hashes
    }

    /// Encode this Bloom filter into a compact binary payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = BinWriter::with_capacity(9 + self.bits.len());
        w.put_u32(self.num_bits as u32);
        w.put_u8(self.num_hashes);
        w.put_u32(self.bits.len() as u32);
        w.put_bytes(&self.bits);
        w.into_vec()
    }

    /// Decode a [`ChunkBloomFilter`] from bytes produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, P2pError> {
        if bytes.len() > MAX_P2P_FRAME_BYTES {
            return Err(P2pError::Protocol("bloom filter payload too large".into()));
        }
        let mut r = BinReader::new(bytes);
        let num_bits = r.get_u32()? as usize;
        let num_hashes = r.get_u8()?;
        let bits = r.get_len_prefixed_u32(MAX_BLOOM_BYTES)?.to_vec();
        r.finish_exact()?;
        if num_hashes == 0 || num_bits == 0 || num_bits != bits.len() * 8 {
            return Err(P2pError::Protocol(format!(
                "invalid bloom filter metadata: num_bits={num_bits}, num_hashes={num_hashes}, bytes={}",
                bits.len()
            )));
        }
        Ok(Self {
            num_bits,
            num_hashes,
            bits,
        })
    }
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn double_hash(key: &ChunkKey) -> (u64, u64) {
    let d = &key.blob_id.digest;
    let w0 = u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]);
    let w1 = u64::from_le_bytes([d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]]);
    let w2 = u64::from_le_bytes([d[16], d[17], d[18], d[19], d[20], d[21], d[22], d[23]]);
    let w3 = u64::from_le_bytes([d[24], d[25], d[26], d[27], d[28], d[29], d[30], d[31]]);
    let salt = (u64::from(key.unit_idx) << 8) | u64::from(key.blob_id.tag.0);
    let h1 = splitmix64(w0 ^ w2 ^ salt);
    let h2 = splitmix64(w1 ^ w3 ^ salt.rotate_left(17)) | 1; // odd step for full period
    (h1, h2)
}

/// Statistics returned by a single [`GossipBloomMesh::gossip_round`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GossipRoundStats {
    pub messages_exchanged: usize,
    pub gossip_bytes: u64,
}

#[derive(Clone, Debug)]
struct PeerFilterView {
    endpoint: PeerEndpoint,
    filter: ChunkBloomFilter,
    version: u64,
}

#[derive(Debug)]
struct GossipNodeState {
    endpoint: PeerEndpoint,
    own_filter: ChunkBloomFilter,
    version: u64,
    known_peers: BTreeMap<String, PeerFilterView>,
}

#[derive(Debug, Default)]
struct GossipAzState {
    nodes: BTreeMap<String, GossipNodeState>,
    round_seq: u64,
    stripe_cursor: AtomicUsize,
}

/// Ephemeral per-AZ gossip membership and Bloom-filter digest exchange mesh.
#[derive(Debug)]
pub struct GossipBloomMesh {
    expected_chunks: usize,
    bits_per_chunk: usize,
    num_hashes: u8,
    zones: RwLock<HashMap<String, GossipAzState>>,
    total_gossip_bytes: AtomicU64,
}

impl GossipBloomMesh {
    /// Construct a new [`GossipBloomMesh`] with explicit Bloom parameters.
    pub fn new(expected_chunks: usize, bits_per_chunk: usize, num_hashes: u8) -> Self {
        Self {
            expected_chunks: expected_chunks.max(1),
            bits_per_chunk: bits_per_chunk.max(1),
            num_hashes: num_hashes.max(1),
            zones: RwLock::new(HashMap::new()),
            total_gossip_bytes: AtomicU64::new(0),
        }
    }

    /// Construct a new [`GossipBloomMesh`] with default Bloom parameters.
    pub fn with_defaults(expected_chunks: usize) -> Self {
        Self::new(
            expected_chunks,
            DEFAULT_BLOOM_BITS_PER_CHUNK,
            DEFAULT_BLOOM_NUM_HASHES,
        )
    }

    fn new_filter(&self) -> ChunkBloomFilter {
        ChunkBloomFilter::new(self.expected_chunks, self.bits_per_chunk, self.num_hashes)
    }

    /// Ensure `peer` is registered in `az` with an initially empty Bloom filter.
    pub fn register_peer(&self, az: &str, peer: PeerEndpoint) {
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let state = zones.entry(az.to_owned()).or_default();
        state
            .nodes
            .entry(peer.peer_id.clone())
            .or_insert_with(|| GossipNodeState {
                endpoint: peer,
                own_filter: self.new_filter(),
                version: 0,
                known_peers: BTreeMap::new(),
            });
    }

    /// Publish a single locally held `chunk` for `peer` in `az`.
    pub fn publish_chunk(&self, az: &str, peer: PeerEndpoint, chunk: ChunkKey) {
        self.publish_chunks(az, peer, &[chunk]);
    }

    /// Publish multiple locally held `chunks` for `peer` in `az`.
    pub fn publish_chunks(&self, az: &str, peer: PeerEndpoint, chunks: &[ChunkKey]) {
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let state = zones.entry(az.to_owned()).or_default();
        let node = state
            .nodes
            .entry(peer.peer_id.clone())
            .or_insert_with(|| GossipNodeState {
                endpoint: peer.clone(),
                own_filter: self.new_filter(),
                version: 0,
                known_peers: BTreeMap::new(),
            });
        node.endpoint = peer;
        for chunk in chunks {
            node.own_filter.insert(chunk);
        }
        node.version = node.version.saturating_add(1);
    }

    /// Perform one push-pull gossip round in `az` where each node exchanges Bloom digests with
    /// up to `fanout` distinct peers, accounting exact wire bytes transferred.
    pub fn gossip_round(&self, az: &str, fanout: usize) -> GossipRoundStats {
        let mut zones = self.zones.write().unwrap_or_else(|e| e.into_inner());
        let Some(state) = zones.get_mut(az) else {
            return GossipRoundStats::default();
        };
        let peer_ids: Vec<String> = state.nodes.keys().cloned().collect();
        let n = peer_ids.len();
        if n <= 1 || fanout == 0 {
            return GossipRoundStats::default();
        }

        state.round_seq = state.round_seq.wrapping_add(1);
        let round = state.round_seq as usize;
        let effective_fanout = fanout.min(n - 1);

        // Build push-pull pairs for this round.
        let mut pairs = Vec::with_capacity(n * effective_fanout);
        for (idx, src_id) in peer_ids.iter().enumerate() {
            for step in 0..effective_fanout {
                let offset = (round.wrapping_add(step).wrapping_mul(2 * step + 1)) % (n - 1) + 1;
                let dst_idx = (idx + offset) % n;
                pairs.push((src_id.clone(), peer_ids[dst_idx].clone()));
            }
        }

        let mut stats = GossipRoundStats::default();
        for (src_id, dst_id) in pairs {
            if src_id == dst_id {
                continue;
            }
            let src_snapshot = build_digest_table(state.nodes.get(&src_id).expect("src exists"));
            let dst_snapshot = build_digest_table(state.nodes.get(&dst_id).expect("dst exists"));

            let push_bytes = digest_table_wire_bytes(&src_snapshot);
            let pull_bytes = digest_table_wire_bytes(&dst_snapshot);
            stats.messages_exchanged += 2;
            stats.gossip_bytes += push_bytes + pull_bytes;

            if let Some(dst_node) = state.nodes.get_mut(&dst_id) {
                merge_digest_table(dst_node, &dst_id, &src_snapshot);
            }
            if let Some(src_node) = state.nodes.get_mut(&src_id) {
                merge_digest_table(src_node, &src_id, &dst_snapshot);
            }
        }

        self.total_gossip_bytes
            .fetch_add(stats.gossip_bytes, Ordering::Relaxed);
        stats
    }

    /// Total gossip digest bytes exchanged across all rounds.
    pub fn total_gossip_bytes(&self) -> u64 {
        self.total_gossip_bytes.load(Ordering::Relaxed)
    }

    /// Look up candidate peers in `az` for `chunks` using local Bloom filter views, ordered
    /// rarest-first with per-AZ peer striping.
    pub fn lookup_rarest_first(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Vec<ChunkPeerPlan> {
        let zones = self.zones.read().unwrap_or_else(|e| e.into_inner());
        let Some(state) = zones.get(az) else {
            return chunks
                .iter()
                .map(|&chunk| ChunkPeerPlan {
                    chunk,
                    seeder_count: 0,
                    peers: Vec::new(),
                })
                .collect();
        };

        let stripe = state.stripe_cursor.fetch_add(1, Ordering::Relaxed);
        let requester_view = exclude_peer.and_then(|pid| state.nodes.get(pid));
        let mut plans = Vec::with_capacity(chunks.len());

        for (chunk_idx, &chunk) in chunks.iter().enumerate() {
            let mut candidates: Vec<PeerEndpoint> = match requester_view {
                Some(node) => node
                    .known_peers
                    .values()
                    .filter(|view| {
                        exclude_peer != Some(view.endpoint.peer_id.as_str())
                            && view.filter.may_contain(&chunk)
                    })
                    .map(|view| view.endpoint.clone())
                    .collect(),
                None => state
                    .nodes
                    .values()
                    .filter(|node| {
                        exclude_peer != Some(node.endpoint.peer_id.as_str())
                            && node.own_filter.may_contain(&chunk)
                    })
                    .map(|node| node.endpoint.clone())
                    .collect(),
            };

            let seeder_count = candidates.len() as u32;
            if candidates.len() > 1 {
                let rot = stripe.wrapping_add(chunk_idx) % candidates.len();
                candidates.rotate_left(rot);
            }
            if candidates.len() > max_peers {
                candidates.truncate(max_peers);
            }

            plans.push(ChunkPeerPlan {
                chunk,
                seeder_count,
                peers: candidates,
            });
        }

        plans.sort_by_key(|p| p.seeder_count);
        plans
    }
}

fn build_digest_table(node: &GossipNodeState) -> Vec<PeerFilterView> {
    let mut table = Vec::with_capacity(1 + node.known_peers.len());
    table.push(PeerFilterView {
        endpoint: node.endpoint.clone(),
        filter: node.own_filter.clone(),
        version: node.version,
    });
    for view in node.known_peers.values() {
        table.push(view.clone());
    }
    table
}

fn digest_table_wire_bytes(table: &[PeerFilterView]) -> u64 {
    table
        .iter()
        .map(|v| {
            // peer_id len + addr len + version(8) + bloom header(9) + bitset bytes
            (v.endpoint.peer_id.len() + v.endpoint.addr.len() + 17 + v.filter.byte_len()) as u64
        })
        .sum()
}

fn merge_digest_table(target: &mut GossipNodeState, target_id: &str, incoming: &[PeerFilterView]) {
    for view in incoming {
        if view.endpoint.peer_id == target_id {
            continue;
        }
        match target.known_peers.get_mut(&view.endpoint.peer_id) {
            Some(existing) if existing.version >= view.version => {}
            Some(existing) => {
                *existing = view.clone();
            }
            None => {
                target
                    .known_peers
                    .insert(view.endpoint.peer_id.clone(), view.clone());
            }
        }
    }
}

/// [`crate::p2p::PeerDirectory`] adapter backed by a local-AZ [`GossipBloomMesh`].
#[derive(Clone, Debug)]
pub struct GossipBloomDirectory {
    mesh: Arc<GossipBloomMesh>,
    fanout: usize,
    gossip_on_announce: bool,
    metrics: Option<Arc<P2pMetrics>>,
}

impl GossipBloomDirectory {
    /// Wrap `mesh` as a [`crate::p2p::PeerDirectory`] with gossip fanout `fanout`.
    pub fn new(mesh: Arc<GossipBloomMesh>, fanout: usize) -> Self {
        Self {
            mesh,
            fanout: fanout.max(1),
            gossip_on_announce: true,
            metrics: None,
        }
    }

    /// Attach a [`P2pMetrics`] handle so gossip wire bytes are accumulated automatically.
    pub fn with_metrics(mut self, metrics: Arc<P2pMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Control whether each `announce` triggers a gossip round automatically (default `true`).
    pub fn with_gossip_on_announce(mut self, enabled: bool) -> Self {
        self.gossip_on_announce = enabled;
        self
    }

    /// Borrow the underlying [`GossipBloomMesh`].
    pub fn mesh(&self) -> &Arc<GossipBloomMesh> {
        &self.mesh
    }

    pub(crate) fn announce_chunks(&self, az: &str, peer: PeerEndpoint, chunks: &[ChunkKey]) {
        self.mesh.publish_chunks(az, peer, chunks);
        if self.gossip_on_announce {
            let stats = self.mesh.gossip_round(az, self.fanout);
            if let Some(m) = &self.metrics {
                m.gossip_bytes
                    .fetch_add(stats.gossip_bytes, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn lookup_chunks(
        &self,
        az: &str,
        chunks: &[ChunkKey],
        exclude_peer: Option<&str>,
        max_peers: usize,
    ) -> Vec<ChunkPeerPlan> {
        self.mesh
            .lookup_rarest_first(az, chunks, exclude_peer, max_peers)
    }
}

#[cfg(test)]
#[path = "gossip_test.rs"]
mod tests;
