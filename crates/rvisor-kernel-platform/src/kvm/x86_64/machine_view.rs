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

pub(super) struct View<'a> {
    cpuid: &'a [Entry],
    pub(super) msrs: &'a [Word],
    pub(super) xsave_size: u32,
}

pub(super) fn decode(bytes: &[u8]) -> Result<View<'_>, PlatformError> {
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
    /// Guest physical address width a machine view reports: CPUID.80000008H EAX[7:0], or a
    /// nonzero EAX[23:16] below it, and KVM's 36 when the leaf is absent or outside the
    /// advertised extended range.
    pub fn gpa_bits(view: &[u8]) -> Result<u8, PlatformError> {
        let cpuid = decode(view)?.cpuid;
        let eax = |leaf| cpuid.iter().find(|e| key(e).0 == leaf).map(|e| e[3]);
        let reaches = eax(0x8000_0000).is_some_and(|max| u32::from_le_bytes(max) >= 0x8000_0008);
        let Some([phys, _, guest, _]) = eax(0x8000_0008).filter(|_| reaches) else {
            return Ok(36);
        };
        Ok(if guest == 0 { phys } else { phys.min(guest) })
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
#[path = "machine_view_test.rs"]
mod tests;
