use std::net::SocketAddr;

use crate::crypto::sha256;

// ===========================================================================
// GLB-Style Consistent-Hash Ring & Primary/Secondary Fallback (Hazard F4.1)
// ===========================================================================

/// Descriptor of an edge SNI proxy node in the GLB consistent-hash ring.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ProxyNode {
    pub node_id: String,
    pub addr: SocketAddr,
    pub draining: bool,
}

/// Decision produced by [`GlbFallbackRouter`] for a flow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GlbDecision {
    /// Terminate the TCP leg and splice locally on this node.
    HandleLocally,
    /// Forward the TCP flow to a peer node (secondary during drain, or primary if migrated).
    ForwardToPeer(ProxyNode),
    /// No healthy nodes available.
    NoHealthyNodes,
}

/// Consistent-hash ring selecting distinct `(primary, secondary)` proxy nodes per flow.
pub struct ConsistentHashRing {
    nodes: Vec<ProxyNode>,
    ring: Vec<(u64, usize)>,
    vnodes_per_node: u32,
}

impl ConsistentHashRing {
    /// Construct a consistent-hash ring with `vnodes_per_node` virtual nodes per physical node.
    pub fn new(nodes: Vec<ProxyNode>, vnodes_per_node: u32) -> Self {
        let vnodes = vnodes_per_node.max(1);
        let mut ring = Vec::with_capacity(nodes.len() * (vnodes as usize));
        for (idx, node) in nodes.iter().enumerate() {
            for v in 0..vnodes {
                let mut key = Vec::with_capacity(node.node_id.len() + 8);
                key.extend_from_slice(node.node_id.as_bytes());
                key.push(b'#');
                key.extend_from_slice(&v.to_le_bytes());
                let digest = sha256(&key);
                let point = u64::from_le_bytes(digest[0..8].try_into().unwrap());
                ring.push((point, idx));
            }
        }
        ring.sort_unstable_by_key(|&(pt, _)| pt);
        Self {
            nodes,
            ring,
            vnodes_per_node: vnodes,
        }
    }

    /// Update the draining flag of a node in place.
    pub fn set_draining(&mut self, node_id: &str, draining: bool) {
        for n in &mut self.nodes {
            if n.node_id == node_id {
                n.draining = draining;
            }
        }
    }

    /// Return the configured virtual nodes per physical node.
    pub const fn vnodes_per_node(&self) -> u32 {
        self.vnodes_per_node
    }

    /// Select distinct `(primary, secondary)` physical nodes for `flow_key`.
    pub fn select_primary_secondary(
        &self,
        flow_key: &[u8],
    ) -> Option<(ProxyNode, Option<ProxyNode>)> {
        if self.ring.is_empty() {
            return None;
        }
        let digest = sha256(flow_key);
        let target = u64::from_le_bytes(digest[0..8].try_into().unwrap());
        let start = match self.ring.binary_search_by_key(&target, |&(pt, _)| pt) {
            Ok(i) | Err(i) => i % self.ring.len(),
        };

        let mut primary_idx: Option<usize> = None;
        let mut secondary_idx: Option<usize> = None;

        for step in 0..self.ring.len() {
            let idx = self.ring[(start + step) % self.ring.len()].1;
            match primary_idx {
                None => primary_idx = Some(idx),
                Some(p) if p != idx => {
                    secondary_idx = Some(idx);
                    break;
                }
                _ => {}
            }
        }

        let primary = self.nodes[primary_idx?].clone();
        let secondary = secondary_idx.map(|i| self.nodes[i].clone());
        Some((primary, secondary))
    }

    /// GLB-style forwarding decision for `local_node_id`:
    /// - If this node already owns the TCP flow, always handle locally.
    /// - If this node is `primary` and NOT draining, handle locally.
    /// - If this node is `primary` and draining, forward to non-draining `secondary`.
    /// - If this node is `secondary` receiving an unfamiliar flow while `primary` is healthy,
    ///   forward to `primary`; otherwise handle locally.
    pub fn glb_decide(
        &self,
        flow_key: &[u8],
        local_node_id: &str,
        has_local_flow: bool,
    ) -> GlbDecision {
        if has_local_flow {
            return GlbDecision::HandleLocally;
        }
        let Some((primary, secondary)) = self.select_primary_secondary(flow_key) else {
            return GlbDecision::NoHealthyNodes;
        };

        if primary.node_id == local_node_id {
            if !primary.draining {
                return GlbDecision::HandleLocally;
            }
            if let Some(sec) = secondary
                && !sec.draining
            {
                return GlbDecision::ForwardToPeer(sec);
            }
            return GlbDecision::NoHealthyNodes;
        }

        if let Some(ref sec) = secondary
            && sec.node_id == local_node_id
        {
            if !primary.draining {
                return GlbDecision::ForwardToPeer(primary);
            }
            if !sec.draining {
                return GlbDecision::HandleLocally;
            }
            return GlbDecision::NoHealthyNodes;
        }

        if !primary.draining {
            GlbDecision::ForwardToPeer(primary)
        } else if let Some(sec) = secondary
            && !sec.draining
        {
            GlbDecision::ForwardToPeer(sec)
        } else {
            GlbDecision::NoHealthyNodes
        }
    }
}
