//! Cache-friendly O(1) open-addressing 4-tuple demux map and cache-line-aligned
//! shard wrapper preventing false sharing across cores.

use std::ops::{Deref, DerefMut};

use crate::tcp::columns::ConnHandle;
use crate::wire::ip::IpAddrBytes;

/// Cache-line-aligned wrapper (`#[repr(align(64))]`) so adjacent shards never share
/// a 64-byte cache line on x86-64 (avoiding false sharing under 16–32T scaling).
#[repr(align(64))]
#[derive(Debug)]
pub struct CacheAligned<T>(pub T);

impl<T> CacheAligned<T> {
    #[inline]
    pub const fn new(val: T) -> Self {
        Self(val)
    }
}

impl<T> Deref for CacheAligned<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for CacheAligned<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// 4-tuple key for O(1) per-shard TCP connection lookup.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FlowKey {
    pub ip_version: u8,
    pub local_port: u16,
    pub remote_port: u16,
    pub local_ip: [u8; 16],
    pub remote_ip: [u8; 16],
}

impl FlowKey {
    #[inline]
    pub fn new(
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
    ) -> Self {
        Self {
            ip_version: local_ip.version,
            local_port,
            remote_port,
            local_ip: local_ip.bytes,
            remote_ip: remote_ip.bytes,
        }
    }

    #[inline]
    pub fn hash(&self) -> u64 {
        let mut h = (self.ip_version as u64)
            | ((self.local_port as u64) << 8)
            | ((self.remote_port as u64) << 24);
        if self.ip_version == 4 {
            let a = u32::from_ne_bytes([
                self.local_ip[0],
                self.local_ip[1],
                self.local_ip[2],
                self.local_ip[3],
            ]) as u64;
            let b = u32::from_ne_bytes([
                self.remote_ip[0],
                self.remote_ip[1],
                self.remote_ip[2],
                self.remote_ip[3],
            ]) as u64;
            h ^= (a << 32) | b;
        } else {
            let a0 = u64::from_ne_bytes(self.local_ip[0..8].try_into().unwrap());
            let a1 = u64::from_ne_bytes(self.local_ip[8..16].try_into().unwrap());
            let b0 = u64::from_ne_bytes(self.remote_ip[0..8].try_into().unwrap());
            let b1 = u64::from_ne_bytes(self.remote_ip[8..16].try_into().unwrap());
            h ^= a0.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ a1 ^ b0.rotate_left(17) ^ b1;
        }
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        h.max(2)
    }
}

#[derive(Copy, Clone)]
struct FlowEntry {
    /// `0` = empty, `1` = tombstone, `>= 2` = live hash.
    hash: u64,
    key: FlowKey,
    handle: ConnHandle,
}

impl Default for FlowEntry {
    fn default() -> Self {
        Self {
            hash: 0,
            key: FlowKey::default(),
            handle: ConnHandle::INVALID,
        }
    }
}

/// Linear-probing open-addressing 4-tuple hash table (zero pointer chasing, rebuilt
/// from frozen `ConnTupleRow` columns on snapshot restore).
#[derive(Clone)]
pub struct FlowMap {
    entries: Vec<FlowEntry>,
    len: usize,
    tombstones: usize,
    mask: usize,
}

impl Default for FlowMap {
    fn default() -> Self {
        Self::with_capacity(64)
    }
}

impl FlowMap {
    pub fn with_capacity(cap: usize) -> Self {
        let size = cap.next_power_of_two().max(64);
        Self {
            entries: vec![FlowEntry::default(); size],
            len: 0,
            tombstones: 0,
            mask: size - 1,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        for e in &mut self.entries {
            e.hash = 0;
        }
        self.len = 0;
        self.tombstones = 0;
    }

    fn rehash(&mut self, new_size: usize) {
        let mut next = Self::with_capacity(new_size);
        for e in &self.entries {
            if e.hash >= 2 {
                next.insert(e.key, e.handle);
            }
        }
        *self = next;
    }

    pub fn insert(&mut self, key: FlowKey, handle: ConnHandle) {
        if (self.len + self.tombstones + 1) * 10 >= self.entries.len() * 6 {
            let new_size = if self.len * 10 >= self.entries.len() * 4 {
                self.entries.len() * 2
            } else {
                self.entries.len()
            };
            self.rehash(new_size);
        }
        let h = key.hash();
        let mut idx = (h as usize) & self.mask;
        let mut first_tombstone = None;
        loop {
            let e = &mut self.entries[idx];
            if e.hash == 0 {
                let dst = if let Some(t) = first_tombstone {
                    self.tombstones = self.tombstones.saturating_sub(1);
                    t
                } else {
                    idx
                };
                self.entries[dst] = FlowEntry {
                    hash: h,
                    key,
                    handle,
                };
                self.len += 1;
                return;
            }
            if e.hash == 1 {
                if first_tombstone.is_none() {
                    first_tombstone = Some(idx);
                }
            } else if e.hash == h && e.key == key {
                e.handle = handle;
                return;
            }
            idx = (idx + 1) & self.mask;
        }
    }

    #[inline]
    pub fn get(&self, key: &FlowKey) -> Option<ConnHandle> {
        let h = key.hash();
        let mut idx = (h as usize) & self.mask;
        loop {
            let e = &self.entries[idx];
            if e.hash == 0 {
                return None;
            }
            if e.hash == h && e.key == *key {
                return Some(e.handle);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    pub fn remove(&mut self, key: &FlowKey) -> Option<ConnHandle> {
        let h = key.hash();
        let mut idx = (h as usize) & self.mask;
        loop {
            let e = &mut self.entries[idx];
            if e.hash == 0 {
                return None;
            }
            if e.hash == h && e.key == *key {
                let old = e.handle;
                e.hash = 1;
                self.len = self.len.saturating_sub(1);
                self.tombstones += 1;
                return Some(old);
            }
            idx = (idx + 1) & self.mask;
        }
    }

    pub fn allocated_bytes(&self) -> usize {
        self.entries.len() * core::mem::size_of::<FlowEntry>()
    }
}

#[cfg(test)]
#[path = "flow_map_test.rs"]
mod tests;
