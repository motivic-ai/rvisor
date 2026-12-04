use std::collections::HashSet;

use super::*;

#[test]
fn driver_version_parse_and_display() {
    let v = DriverVersion::parse("570.133.07").unwrap();
    assert_eq!(v, DriverVersion::new(570, 133, 7));
    assert_eq!(v.to_string(), "570.133.07");

    let v2 = DriverVersion::parse("550.54").unwrap();
    assert_eq!(v2, DriverVersion::new(550, 54, 0));

    assert!(DriverVersion::parse("550").is_err());
    assert!(DriverVersion::parse("550.54.15.1").is_err());
    assert!(DriverVersion::parse("abc.1.2").is_err());
}

#[test]
fn capability_bitops_and_display() {
    let caps = DriverCapabilities::COMPUTE | DriverCapabilities::UTILITY;
    assert_eq!(caps, DriverCapabilities::DEFAULT);
    assert!(caps.contains(DriverCapabilities::COMPUTE));
    assert!(!caps.contains(DriverCapabilities::GRAPHICS));
    assert_eq!(caps.to_string(), "compute,utility");
    assert_eq!(DriverCapabilities::NONE.to_string(), "none");
    assert!(DriverCapabilities::from_bits(caps.bits()) == Some(caps));
    assert!(DriverCapabilities::from_bits(1 << 31).is_none());
}

fn verify_static_index_invariants<T>(
    label: &str,
    idx: &versions::StaticIndex,
    all: &'static [T],
    (start, end): (u32, u32),
    key_of: impl Fn(&T) -> u32,
) {
    let table = versions::span(all, (start, end));
    let cap = idx.slots().len();
    assert!(
        cap >= 16 && cap.is_power_of_two(),
        "[{label}] slots len {cap} must be power-of-two >= 16"
    );
    assert_eq!(idx.mask as usize, cap - 1, "[{label}] invalid mask");
    assert_eq!(
        idx.shift,
        32 - cap.trailing_zeros(),
        "[{label}] invalid shift"
    );
    assert_eq!(idx.mult & 1, 1, "[{label}] multiplier must be odd");

    let mut empty_slots = 0usize;
    let mut seen_keys = HashSet::new();
    let mut seen_indices = HashSet::new();
    let mut occupied_slot_positions = Vec::new();

    for (slot_pos, &(stored_key, spec_idx)) in idx.slots().iter().enumerate() {
        if spec_idx == u16::MAX {
            empty_slots += 1;
        } else {
            let i = spec_idx as usize;
            assert!(
                (start as usize..end as usize).contains(&i),
                "[{label}] slot {slot_pos} points outside the profile's span ({i} not in {start}..{end})"
            );
            assert_eq!(
                key_of(&all[i]),
                stored_key,
                "[{label}] slot {slot_pos} key mismatch"
            );
            assert!(
                seen_keys.insert(stored_key),
                "[{label}] duplicate key 0x{stored_key:x} in index"
            );
            assert!(
                seen_indices.insert(i),
                "[{label}] duplicate spec index {i} in index"
            );
            occupied_slot_positions.push(slot_pos);
        }
    }

    // Load factor <= 50% guarantees >= 50% empty sentinel slots so linear probing always terminates.
    assert!(
        empty_slots * 2 >= cap,
        "[{label}] empty_slots={empty_slots} < cap/2 ({})",
        cap / 2
    );
    assert_eq!(
        seen_indices.len(),
        table.len(),
        "[{label}] index entry count != table len"
    );

    // Every table entry must be found at its exact pointer.
    for entry in table {
        let k = key_of(entry);
        let found = idx
            .lookup(all, k)
            .unwrap_or_else(|| panic!("[{label}] missing key 0x{k:x}"));
        assert!(core::ptr::eq(found, entry));
    }

    // Boundary miss paths (0 when absent, u32::MAX when absent).
    if !seen_keys.contains(&0) {
        assert!(idx.lookup(all, 0).is_none(), "[{label}] key=0 must miss");
    }
    if !seen_keys.contains(&u32::MAX) {
        assert!(
            idx.lookup(all, u32::MAX).is_none(),
            "[{label}] key=u32::MAX must miss"
        );
    }

    // Collision-chain miss test: synthesize keys that hash directly onto occupied slots
    // (via modular inverse of odd multiplier `mult` mod 2^32) to force linear probe chains
    // that terminate at an empty sentinel without panicking or looping.
    let inv_mult = mod_inv_u32(idx.mult);
    for &target_slot in &occupied_slot_positions {
        let mut probe_nonce = 1u32;
        let miss_key = loop {
            let hashed_word = ((target_slot as u32) << idx.shift) | probe_nonce;
            let candidate = hashed_word.wrapping_mul(inv_mult);
            if !seen_keys.contains(&candidate) {
                break candidate;
            }
            probe_nonce = probe_nonce.wrapping_add(1);
        };
        assert_eq!(
            (miss_key.wrapping_mul(idx.mult) >> idx.shift) as usize,
            target_slot
        );
        assert!(
            idx.lookup(all, miss_key).is_none(),
            "[{label}] collision-chain miss key 0x{miss_key:x} targeting slot {target_slot} falsely matched"
        );
    }
}

/// Computes multiplicative inverse of an odd `u32` modulo 2^32 via Newton iteration.
fn mod_inv_u32(a: u32) -> u32 {
    let mut x = a;
    for _ in 0..5 {
        x = x.wrapping_mul(2u32.wrapping_sub(a.wrapping_mul(x)));
    }
    debug_assert_eq!(a.wrapping_mul(x), 1);
    x
}

#[test]
fn static_index_invariants_across_all_profiles_and_tables() {
    let profiles = [
        AbiProfile::R550,
        AbiProfile::R570,
        AbiProfile::R580Dot178,
        AbiProfile::R580,
        AbiProfile::R595,
        AbiProfile::R615,
        AbiProfile::R620,
    ];
    for profile in profiles {
        let t = versions::profile_tables(profile);
        verify_static_index_invariants(
            &format!("{profile:?}/frontend"),
            &t.frontend_idx,
            &versions::FRONTEND,
            t.frontend,
            |s| s.nr,
        );
        verify_static_index_invariants(
            &format!("{profile:?}/rm_alloc"),
            &t.rm_alloc_idx,
            &versions::RM_ALLOC,
            t.rm_alloc,
            |s| s.class_id.raw(),
        );
        verify_static_index_invariants(
            &format!("{profile:?}/rm_control"),
            &t.rm_control_idx,
            &versions::RM_CONTROL,
            t.rm_control,
            |s| s.cmd,
        );
        verify_static_index_invariants(
            &format!("{profile:?}/uvm"),
            &t.uvm_idx,
            &versions::UVM,
            t.uvm,
            |s| s.cmd,
        );
    }
}
