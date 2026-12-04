use super::super::X86_64;
use super::*;

#[test]
fn encoding_and_first_difference() {
    let mut entries = [KvmCpuidEntry2 {
        function: 7,
        index: 1,
        flags: 1,
        eax: 2,
        ebx: 3,
        ecx: 4,
        edx: 5,
        padding: [u32::MAX; 3],
    }];
    let saved = encode(&mut entries, &[0x10], 4096);
    let words = [4096u32, 1, 7, 1, 1, 2, 3, 4, 5, 0x10];
    assert_eq!(
        saved,
        words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>()
    );
    assert_eq!(compare(&saved, &saved), Ok(()));
    for (host, mismatch) in [
        (
            encode(&mut entries, &[0x11], 4096),
            MachineMismatch::MsrList,
        ),
        (
            encode(&mut entries, &[0x10], 8192),
            MachineMismatch::ExtendedStateSize {
                saved: 4096,
                host: 8192,
            },
        ),
        (
            encode(&mut [], &[0x10], 4096),
            MachineMismatch::Cpuid {
                leaf: 7,
                subleaf: 1,
                register: "presence",
                saved: 1,
                host: 0,
            },
        ),
    ] {
        assert_eq!(
            compare(&saved, &host),
            Err(MachineRestoreError::Mismatch(mismatch))
        );
    }
    entries[0].flags = 0;
    let host = encode(&mut entries, &[0x10], 4096);
    assert_eq!(
        compare(&saved, &host),
        Err(MachineRestoreError::Mismatch(MachineMismatch::Cpuid {
            leaf: 7,
            subleaf: 1,
            register: "flags",
            saved: 1,
            host: 0,
        }))
    );
    entries[0].flags = 1;
    entries[0].ecx = 42;
    let host = encode(&mut entries, &[0x10], 4096);
    assert_eq!(
        compare(&saved, &host),
        Err(MachineRestoreError::Mismatch(MachineMismatch::Cpuid {
            leaf: 7,
            subleaf: 1,
            register: "ECX",
            saved: 4,
            host: 42,
        }))
    );
}

#[test]
fn gpa_bits_is_the_narrower_cpuid_width_or_kvms_fallback() {
    let view = |max_leaf, eax| {
        let mut entries = [KvmCpuidEntry2::default(); 2];
        (entries[0].function, entries[0].eax) = (0x8000_0000, max_leaf);
        (entries[1].function, entries[1].eax) = (0x8000_0008, eax);
        encode(&mut entries, &[], 0)
    };
    for (max_leaf, eax, bits) in [
        (0x8000_0008, 0x0000_3028, 40),
        (0x8000_0008, 0x0030_3034, 48),
        (0x8000_0008, 0x0034_3028, 40),
        (0x8000_0007, 0x0000_3028, 36),
    ] {
        assert_eq!(X86_64::gpa_bits(&view(max_leaf, eax)), Ok(bits));
    }
    let no_leaves = encode(&mut [], &[], 0);
    assert_eq!(X86_64::gpa_bits(&no_leaves), Ok(36));
    let mut cut = view(0x8000_0008, 0x3028);
    cut.pop();
    assert_eq!(X86_64::gpa_bits(&cut), Err(PlatformError::InvalidArgument));
}

#[test]
fn compare_refuses_an_unmatched_cpuid_suffix() {
    let mut entries = [KvmCpuidEntry2::default(); 2];
    entries[1].function = 7;
    let short = encode(&mut entries[..1], &[0x10], 4096);
    let long = encode(&mut entries, &[0x10], 4096);
    for (saved, host, present) in [(&short, &long, 0), (&long, &short, 1)] {
        assert_eq!(
            compare(saved, host),
            Err(MachineRestoreError::Mismatch(MachineMismatch::Cpuid {
                leaf: 7,
                subleaf: 0,
                register: "presence",
                saved: present,
                host: 1 - present,
            }))
        );
    }
}
