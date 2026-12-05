//! Bounded TLV/blob `PlacementSpec` encoding (`#2901`, `#2902`).
//!
//! Carries rich placement constraints (gang group ID/rank/world size, GPU topology affinity,
//! multi-region fallback preferences, and exact GPU class) alongside the fixed 256-byte
//! [`crate::JobCreateRequest`] header without bloating the hot-path log record.

use std::collections::BTreeSet;

use crate::Digest;
use crate::WireError;
use crate::constraints::validate_region_name;
use crate::gpu::GpuAffinitySpec;
use crate::group::MAX_GROUP_WORLD_SIZE;
use crate::worker::validate_vivid_cpu_tag;

/// Current binary TLV encoding version for [`PlacementSpec`].
pub const PLACEMENT_SPEC_VERSION: u8 = 1;

/// Hard upper bound on encoded [`PlacementSpec`] blob length in bytes.
pub const MAX_PLACEMENT_SPEC_BYTES: usize = 2048;

/// Maximum number of ordered fallback regions carried in a [`PlacementSpec`].
pub const MAX_PLACEMENT_FALLBACK_REGIONS: usize = 32;

/// Maximum byte length of an exact GPU class selector carried in a [`PlacementSpec`].
pub const MAX_PLACEMENT_GPU_CLASS_LEN: usize = 64;

const HEADER_LEN: usize = 2; // version: u8, tlv_count: u8
const TLV_PREFIX_LEN: usize = 3; // tag: u8, len: u16 LE

const TAG_GANG_GROUP_ID: u8 = 1;
const TAG_GANG_RANK: u8 = 2;
const TAG_GANG_WORLD_SIZE: u8 = 3;
const TAG_GPU_AFFINITY: u8 = 4;
const TAG_FALLBACK_REGIONS: u8 = 5;
const TAG_EXACT_GPU_CLASS: u8 = 6;
const TAG_VIVID_CPU_TAG: u8 = 7;
const TAG_VIVID_MACHINE_VIEW_DIGEST: u8 = 8;

const FALLBACK_FLAG_ALLOW_FALLBACK: u8 = 1 << 0;
const FALLBACK_VALID_FLAGS: u8 = FALLBACK_FLAG_ALLOW_FALLBACK;

/// Rich, bounded placement constraints carried alongside a fixed-size [`crate::JobCreateRequest`].
///
/// Binary TLV wire layout (little-endian, versioned, strictly validated):
/// - `0`: `version: u8` ([`PLACEMENT_SPEC_VERSION`])
/// - `1`: `tlv_count: u8`
/// - Repeated `tlv_count` times in strictly ascending tag order:
///   - `tag: u8` (`1..=6`)
///   - `len: u16` (little-endian value length)
///   - `value: [u8; len]`
///
/// Total encoded size is strictly bounded by [`MAX_PLACEMENT_SPEC_BYTES`] (`2048` bytes).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlacementSpec {
    /// Owning `JobGroup` identifier when this job is a member of a gang/group.
    pub gang_group_id: Option<u64>,
    /// 0-based member rank within `gang_group_id`.
    pub gang_rank: Option<u16>,
    /// Total `world_size` of `gang_group_id` (`1..=MAX_GROUP_WORLD_SIZE`).
    pub gang_world_size: Option<u16>,
    /// Intra-host / multi-node GPU topology affinity constraints.
    pub gpu_affinity: Option<GpuAffinitySpec>,
    /// Ordered list of preferred / fallback region names (`regions` / `fallback_regions`).
    pub fallback_regions: Vec<String>,
    /// Whether automatic failover across `fallback_regions` is permitted.
    pub region_fallback: bool,
    /// Optional exact GPU class / model selector (e.g. `"h100-sxm5-80gb"`).
    pub exact_gpu_class: Option<String>,
    /// Optional curated Vivid CPU generation tag required on target workers (`#2156`).
    pub vivid_cpu_tag: Option<String>,
    /// Optional fail-closed Vivid machine view digest required when restoring a snapshot
    /// without a curated `cpu_tag` (`#2156`). Must be non-zero when `Some`.
    pub vivid_machine_view_digest: Option<Digest>,
}

impl PlacementSpec {
    /// Returns `true` when no extended placement constraints are set (zero-alloc fast path).
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.gang_group_id.is_none()
            && self.gang_rank.is_none()
            && self.gang_world_size.is_none()
            && self.gpu_affinity.is_none()
            && self.fallback_regions.is_empty()
            && !self.region_fallback
            && self.exact_gpu_class.is_none()
            && self.vivid_cpu_tag.is_none()
            && self.vivid_machine_view_digest.is_none()
    }

    /// Validates all fields and cross-field invariants.
    pub fn validate(&self) -> Result<(), WireError> {
        if let Some(group_id) = self.gang_group_id
            && group_id == 0
        {
            return Err(WireError::InvalidField("placement_spec.gang_group_id"));
        }
        if let Some(world_size) = self.gang_world_size
            && (world_size == 0 || world_size > MAX_GROUP_WORLD_SIZE)
        {
            return Err(WireError::InvalidField("placement_spec.gang_world_size"));
        }
        if let (Some(rank), Some(world_size)) = (self.gang_rank, self.gang_world_size)
            && rank >= world_size
        {
            return Err(WireError::InvalidField("placement_spec.gang_rank"));
        }
        if (self.gang_rank.is_some() || self.gang_world_size.is_some())
            && self.gang_group_id.is_none()
        {
            return Err(WireError::InvalidField("placement_spec.gang_group_id"));
        }
        if let Some(affinity) = self.gpu_affinity {
            affinity.validate()?;
        }
        if self.fallback_regions.len() > MAX_PLACEMENT_FALLBACK_REGIONS {
            return Err(WireError::InvalidField("placement_spec.fallback_regions"));
        }
        if self.region_fallback && self.fallback_regions.is_empty() {
            return Err(WireError::InvalidField("placement_spec.region_fallback"));
        }
        if !self.fallback_regions.is_empty() {
            let mut seen = BTreeSet::new();
            for region in &self.fallback_regions {
                if validate_region_name(region).is_err() {
                    return Err(WireError::InvalidField("placement_spec.fallback_regions"));
                }
                if !seen.insert(region.as_str()) {
                    return Err(WireError::InvalidField("placement_spec.fallback_regions"));
                }
            }
        }
        if let Some(ref gpu_class) = self.exact_gpu_class
            && (gpu_class.is_empty()
                || gpu_class.len() > MAX_PLACEMENT_GPU_CLASS_LEN
                || !gpu_class.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(WireError::InvalidField("placement_spec.exact_gpu_class"));
        }
        if let Some(ref tag) = self.vivid_cpu_tag {
            validate_vivid_cpu_tag(tag)
                .map_err(|_| WireError::InvalidField("placement_spec.vivid_cpu_tag"))?;
        }
        if let Some(digest) = self.vivid_machine_view_digest
            && digest == [0; 32]
        {
            return Err(WireError::InvalidField(
                "placement_spec.vivid_machine_view_digest",
            ));
        }
        Ok(())
    }

    /// Encode into a freshly allocated bounded TLV byte vector.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// Encode into `out` (appending), enforcing [`MAX_PLACEMENT_SPEC_BYTES`].
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        self.validate()?;
        let start_len = out.len();
        out.push(PLACEMENT_SPEC_VERSION);
        let count_pos = out.len();
        out.push(0); // placeholder for tlv_count
        let mut tlv_count: u8 = 0;

        if let Some(group_id) = self.gang_group_id {
            push_tlv(out, TAG_GANG_GROUP_ID, &group_id.to_le_bytes());
            tlv_count += 1;
        }
        if let Some(rank) = self.gang_rank {
            push_tlv(out, TAG_GANG_RANK, &rank.to_le_bytes());
            tlv_count += 1;
        }
        if let Some(world_size) = self.gang_world_size {
            push_tlv(out, TAG_GANG_WORLD_SIZE, &world_size.to_le_bytes());
            tlv_count += 1;
        }
        if let Some(affinity) = self.gpu_affinity {
            let encoded = affinity.encode()?;
            push_tlv(out, TAG_GPU_AFFINITY, &encoded);
            tlv_count += 1;
        }
        if !self.fallback_regions.is_empty() {
            let mut val = Vec::with_capacity(2 + self.fallback_regions.len() * 12);
            let flags = if self.region_fallback {
                FALLBACK_FLAG_ALLOW_FALLBACK
            } else {
                0
            };
            val.push(flags);
            val.push(self.fallback_regions.len() as u8);
            for region in &self.fallback_regions {
                let bytes = region.as_bytes();
                let len = u8::try_from(bytes.len())
                    .map_err(|_| WireError::InvalidField("placement_spec.fallback_regions"))?;
                val.push(len);
                val.extend_from_slice(bytes);
            }
            push_tlv(out, TAG_FALLBACK_REGIONS, &val);
            tlv_count += 1;
        }
        if let Some(ref gpu_class) = self.exact_gpu_class {
            push_tlv(out, TAG_EXACT_GPU_CLASS, gpu_class.as_bytes());
            tlv_count += 1;
        }
        if let Some(ref tag) = self.vivid_cpu_tag {
            push_tlv(out, TAG_VIVID_CPU_TAG, tag.as_bytes());
            tlv_count += 1;
        }
        if let Some(digest) = self.vivid_machine_view_digest {
            push_tlv(out, TAG_VIVID_MACHINE_VIEW_DIGEST, &digest);
            tlv_count += 1;
        }

        out[count_pos] = tlv_count;
        let written = out.len() - start_len;
        if written > MAX_PLACEMENT_SPEC_BYTES {
            out.truncate(start_len);
            return Err(WireError::InvalidField("placement_spec.max_bytes"));
        }
        Ok(())
    }

    /// Decode a bounded TLV byte slice into a validated [`PlacementSpec`].
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() > MAX_PLACEMENT_SPEC_BYTES {
            return Err(WireError::InvalidField("placement_spec.max_bytes"));
        }
        if bytes.len() < HEADER_LEN {
            return Err(WireError::BufferTooShort {
                expected: HEADER_LEN,
                actual: bytes.len(),
            });
        }
        let version = bytes[0];
        if version != PLACEMENT_SPEC_VERSION {
            return Err(WireError::UnsupportedVersion(u16::from(version)));
        }
        let tlv_count = usize::from(bytes[1]);
        let mut pos = HEADER_LEN;
        let mut prev_tag: u8 = 0;
        let mut spec = Self::default();

        for _ in 0..tlv_count {
            if bytes.len() - pos < TLV_PREFIX_LEN {
                return Err(WireError::BufferTooShort {
                    expected: pos + TLV_PREFIX_LEN,
                    actual: bytes.len(),
                });
            }
            let tag = bytes[pos];
            let len = usize::from(u16::from_le_bytes([bytes[pos + 1], bytes[pos + 2]]));
            pos += TLV_PREFIX_LEN;
            if tag <= prev_tag {
                return Err(WireError::InvalidField("placement_spec.tag_order"));
            }
            prev_tag = tag;
            if bytes.len() - pos < len {
                return Err(WireError::BufferTooShort {
                    expected: pos + len,
                    actual: bytes.len(),
                });
            }
            let val = &bytes[pos..pos + len];
            pos += len;

            match tag {
                TAG_GANG_GROUP_ID => {
                    if val.len() != 8 {
                        return Err(WireError::InvalidField("placement_spec.gang_group_id"));
                    }
                    spec.gang_group_id = Some(u64::from_le_bytes(val.try_into().unwrap()));
                }
                TAG_GANG_RANK => {
                    if val.len() != 2 {
                        return Err(WireError::InvalidField("placement_spec.gang_rank"));
                    }
                    spec.gang_rank = Some(u16::from_le_bytes([val[0], val[1]]));
                }
                TAG_GANG_WORLD_SIZE => {
                    if val.len() != 2 {
                        return Err(WireError::InvalidField("placement_spec.gang_world_size"));
                    }
                    spec.gang_world_size = Some(u16::from_le_bytes([val[0], val[1]]));
                }
                TAG_GPU_AFFINITY => {
                    if val.len() != GpuAffinitySpec::WIRE_LEN {
                        return Err(WireError::InvalidField("placement_spec.gpu_affinity"));
                    }
                    spec.gpu_affinity = Some(GpuAffinitySpec::decode(val)?);
                }
                TAG_FALLBACK_REGIONS => {
                    if val.len() < 2 {
                        return Err(WireError::InvalidField("placement_spec.fallback_regions"));
                    }
                    let flags = val[0];
                    if (flags & !FALLBACK_VALID_FLAGS) != 0 {
                        return Err(WireError::NonZeroReserved("placement_spec.fallback_flags"));
                    }
                    spec.region_fallback = (flags & FALLBACK_FLAG_ALLOW_FALLBACK) != 0;
                    let count = usize::from(val[1]);
                    if count == 0 || count > MAX_PLACEMENT_FALLBACK_REGIONS {
                        return Err(WireError::InvalidField("placement_spec.fallback_regions"));
                    }
                    let mut rpos = 2;
                    let mut regions = Vec::with_capacity(count);
                    for _ in 0..count {
                        if rpos >= val.len() {
                            return Err(WireError::BufferTooShort {
                                expected: rpos + 1,
                                actual: val.len(),
                            });
                        }
                        let rlen = usize::from(val[rpos]);
                        rpos += 1;
                        if val.len() - rpos < rlen {
                            return Err(WireError::BufferTooShort {
                                expected: rpos + rlen,
                                actual: val.len(),
                            });
                        }
                        let s = std::str::from_utf8(&val[rpos..rpos + rlen])
                            .map_err(|_| {
                                WireError::InvalidField("placement_spec.fallback_regions")
                            })?
                            .to_owned();
                        rpos += rlen;
                        regions.push(s);
                    }
                    if rpos != val.len() {
                        return Err(WireError::TrailingBytes(val.len() - rpos));
                    }
                    spec.fallback_regions = regions;
                }
                TAG_EXACT_GPU_CLASS => {
                    let s = std::str::from_utf8(val)
                        .map_err(|_| WireError::InvalidField("placement_spec.exact_gpu_class"))?
                        .to_owned();
                    spec.exact_gpu_class = Some(s);
                }
                TAG_VIVID_CPU_TAG => {
                    let s = std::str::from_utf8(val)
                        .map_err(|_| WireError::InvalidField("placement_spec.vivid_cpu_tag"))?
                        .to_owned();
                    spec.vivid_cpu_tag = Some(s);
                }
                TAG_VIVID_MACHINE_VIEW_DIGEST => {
                    if val.len() != 32 {
                        return Err(WireError::InvalidField(
                            "placement_spec.vivid_machine_view_digest",
                        ));
                    }
                    let mut digest = [0u8; 32];
                    digest.copy_from_slice(val);
                    spec.vivid_machine_view_digest = Some(digest);
                }
                other => {
                    return Err(WireError::InvalidDiscriminant {
                        field: "placement_spec.tag",
                        value: u64::from(other),
                    });
                }
            }
        }

        if pos != bytes.len() {
            return Err(WireError::TrailingBytes(bytes.len() - pos));
        }

        spec.validate()?;
        Ok(spec)
    }
}

fn push_tlv(out: &mut Vec<u8>, tag: u8, val: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(val.len() as u16).to_le_bytes());
    out.extend_from_slice(val);
}

#[cfg(test)]
#[path = "placement_spec_test.rs"]
mod tests;
