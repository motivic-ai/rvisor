use rvisor_kernel_core::PlatformError;

use super::super::machine::{MachineMismatch, MachineRestoreError};
use super::uapi::KvmCpuidEntry2;

pub(super) fn encode(cpuid: &mut [KvmCpuidEntry2], msrs: &[u32], xsave_size: u32) -> Vec<u8> {
    cpuid.sort_by_key(|e| (e.function, e.index));
    let mut out = Vec::with_capacity(8 + cpuid.len() * 28 + msrs.len() * 4);
    out.extend_from_slice(&xsave_size.to_le_bytes());
    out.extend_from_slice(&(cpuid.len() as u32).to_le_bytes());
    for e in cpuid {
        for word in [e.function, e.index, e.flags, e.eax, e.ebx, e.ecx, e.edx] {
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
    for msr in msrs {
        out.extend_from_slice(&msr.to_le_bytes());
    }
    out
}

type Word = [u8; 4];
type Entry = [Word; 7];

struct View<'a> {
    cpuid: &'a [Entry],
    msrs: &'a [Word],
    xsave_size: u32,
}

fn decode(bytes: &[u8]) -> Result<View<'_>, PlatformError> {
    let (words, tail) = bytes.as_chunks::<4>();
    let [size, count, words @ ..] = words else {
        return Err(PlatformError::InvalidArgument);
    };
    let len = u32::from_le_bytes(*count) as usize * 7;
    let (cpuid, msrs) = words
        .split_at_checked(len)
        .ok_or(PlatformError::InvalidArgument)?;
    if !tail.is_empty() {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(View {
        cpuid: cpuid.as_chunks::<7>().0,
        msrs,
        xsave_size: u32::from_le_bytes(*size),
    })
}

fn key(e: &Entry) -> (u32, u32) {
    (u32::from_le_bytes(e[0]), u32::from_le_bytes(e[1]))
}

impl super::X86_64 {
    /// Physical address width advertised by CPUID.80000008H:EAX[7:0] in a machine view.
    pub fn phys_addr_bits(view: &[u8]) -> Result<u8, PlatformError> {
        let cpuid = decode(view)?.cpuid;
        let index = cpuid
            .binary_search_by_key(&(0x8000_0008, 0), key)
            .map_err(|_| PlatformError::InvalidArgument)?;
        Ok(cpuid[index][3][0])
    }
}

fn missing(entry: &Entry, in_saved: bool) -> MachineRestoreError {
    let (leaf, subleaf) = key(entry);
    MachineRestoreError::Mismatch(MachineMismatch::Cpuid {
        leaf,
        subleaf,
        register: "presence",
        saved: u32::from(in_saved),
        host: u32::from(!in_saved),
    })
}

pub(super) fn compare(saved: &[u8], host: &[u8]) -> Result<(), MachineRestoreError> {
    if saved == host {
        return Ok(());
    }
    let saved = decode(saved)?;
    let host = decode(host)?;
    for (a, b) in saved.cpuid.iter().zip(host.cpuid) {
        let (leaf, subleaf) = key(a);
        match (leaf, subleaf).cmp(&key(b)) {
            std::cmp::Ordering::Less => return Err(missing(a, true)),
            std::cmp::Ordering::Greater => return Err(missing(b, false)),
            std::cmp::Ordering::Equal => {}
        }
        for (i, register) in ["flags", "EAX", "EBX", "ECX", "EDX"]
            .into_iter()
            .enumerate()
        {
            if a[i + 2] != b[i + 2] {
                return Err(MachineRestoreError::Mismatch(MachineMismatch::Cpuid {
                    leaf,
                    subleaf,
                    register,
                    saved: u32::from_le_bytes(a[i + 2]),
                    host: u32::from_le_bytes(b[i + 2]),
                }));
            }
        }
    }
    if let Some(entry) = saved.cpuid.get(host.cpuid.len()) {
        return Err(missing(entry, true));
    }
    if let Some(entry) = host.cpuid.get(saved.cpuid.len()) {
        return Err(missing(entry, false));
    }
    if saved.msrs != host.msrs {
        return Err(MachineRestoreError::Mismatch(MachineMismatch::MsrList));
    }
    if saved.xsave_size != host.xsave_size {
        return Err(MachineRestoreError::Mismatch(
            MachineMismatch::ExtendedStateSize {
                saved: saved.xsave_size,
                host: host.xsave_size,
            },
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
}
