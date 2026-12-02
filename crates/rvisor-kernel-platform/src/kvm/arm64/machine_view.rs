//! Little-endian arm64 machine view: target and seven feature words (u32), a u32 count
//! and sorted u64 register ids, a u32 count and sorted (u64 id, u64 value) pairs,
//! then GICD_TYPER, GICD_IIDR and GICD_TYPER2 (u32).
//!
//! Not covered: a host whose cores are of more than one kind. A guest reads `MIDR_EL1`,
//! `REVIDR_EL1` and `AIDR_EL1` from the core it runs on and KVM reports one core's, so two
//! such hosts can have equal views; the two host reads, and on Linux 6.2 the cache
//! geometry, are of the calling thread's core, so one such host can give two views that
//! differ. sysfs lists the identification of every online core
//! (`cpuN/regs/identification`), but reading it costs file reads per online core for every
//! machine built, which a host with one kind of core pays for nothing. One file is read:
//! core 0's `smidr_el1`, which a host with SME has and which a guest reads from the
//! hardware on a KVM that does not trap it.
//!
//! Also not covered, so equal views do not show these equal, is what a guest can read
//! that KVM gives userspace no way to: `ICC_CTLR_EL1.RSS` and `.ExtRange` as a guest with
//! direct access to the CPU interface reads them, and `DBGAUTHSTATUS_EL1`.

use std::os::fd::RawFd;

use rvisor_kernel_core::PlatformError;

use super::super::machine::{MachineMismatch, MachineRestoreError};
use super::machine_state::{
    Reader, get_device_attr_u32, get_device_attr_u64, get_one_reg_bytes, get_one_reg_u64,
    get_reg_list, reg_size_bytes, vgic_attr_mpidr,
};
use super::uapi::{
    GICD_IIDR, GICD_TYPER, GICD_TYPER2, ICC_CTLR_EL1, KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
    KVM_DEV_ARM_VGIC_GRP_DIST_REGS, KVM_REG_ARM_COPROC_DEMUX, KVM_REG_ARM_COPROC_FW,
    KVM_REG_ARM_COPROC_FW_FEAT_BMAP, KVM_REG_ARM_COPROC_MASK, KVM_REG_ARM_COPROC_SHIFT,
    KVM_REG_ARM64_SYSREG_MPIDR_EL1, KVM_REG_ARM64_SYSREG_U64, KVM_REG_SIZE_MASK, KVM_REG_SIZE_U64,
    KvmVcpuInit, arm64_sys_reg,
};

const MIDR_EL1: u64 = arm64_sys_reg(3, 0, 0, 0, 0);
const REVIDR_EL1: u64 = arm64_sys_reg(3, 0, 0, 0, 6);
const FIRST_ID_REG: u64 = arm64_sys_reg(3, 0, 0, 1, 0);
const LAST_ID_REG: u64 = arm64_sys_reg(3, 0, 0, 7, 7);
const CLIDR_EL1: u64 = arm64_sys_reg(3, 1, 0, 0, 1);
const SMIDR_EL1: u64 = arm64_sys_reg(3, 1, 0, 0, 6);
const AIDR_EL1: u64 = arm64_sys_reg(3, 1, 0, 0, 7);
const CTR_EL0: u64 = arm64_sys_reg(3, 3, 0, 0, 1);
const CNTFRQ_EL0: u64 = arm64_sys_reg(3, 3, 14, 0, 0);
const DCZID_EL0: u64 = arm64_sys_reg(3, 3, 0, 0, 7);
const ICC_CTLR_FIXED_FIELDS: u64 = 0x000c_ff00;

fn identification_reg(id: u64) -> bool {
    let coproc = (id & KVM_REG_ARM_COPROC_MASK) >> KVM_REG_ARM_COPROC_SHIFT;
    matches!(
        coproc,
        KVM_REG_ARM_COPROC_DEMUX | KVM_REG_ARM_COPROC_FW | KVM_REG_ARM_COPROC_FW_FEAT_BMAP
    ) || matches!(
        (id & !KVM_REG_SIZE_MASK) | KVM_REG_SIZE_U64,
        MIDR_EL1 | REVIDR_EL1 | FIRST_ID_REG..=LAST_ID_REG | CLIDR_EL1 | AIDR_EL1 | CTR_EL0
    )
}

pub(super) fn read(
    init: &KvmVcpuInit,
    vcpu_fd: RawFd,
    gic_fd: RawFd,
) -> Result<Vec<u8>, PlatformError> {
    let mut ids = get_reg_list(vcpu_fd)?;
    let mut regs = Vec::new();
    for &id in &ids {
        if identification_reg(id) {
            let value = match *get_one_reg_bytes(vcpu_fd, id, reg_size_bytes(id))? {
                [a, b, c, d] => u64::from(u32::from_ne_bytes([a, b, c, d])),
                [a, b, c, d, e, f, g, h] => u64::from_ne_bytes([a, b, c, d, e, f, g, h]),
                _ => return Err(PlatformError::Unsupported),
            };
            regs.push((id, value));
        }
    }

    let dczid: u64;
    // SAFETY: Linux arm64 exposes this read-only register to EL0. The instruction touches no memory.
    unsafe {
        core::arch::asm!("mrs {}, dczid_el0", out(reg) dczid, options(nomem, nostack, preserves_flags));
    }
    regs.push((DCZID_EL0, dczid));
    regs.push((CNTFRQ_EL0, crate::vdso::arm64::read_cntfrq_el0()));
    if let Ok(text) =
        std::fs::read_to_string("/sys/devices/system/cpu/cpu0/regs/identification/smidr_el1")
        && let Some(hex) = text.trim().strip_prefix("0x")
        && let Ok(smidr) = u64::from_str_radix(hex, 16)
    {
        regs.push((SMIDR_EL1, smidr));
    }

    let mpidr = get_one_reg_u64(vcpu_fd, KVM_REG_ARM64_SYSREG_MPIDR_EL1)?;
    let ctlr = get_device_attr_u64(
        gic_fd,
        KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
        vgic_attr_mpidr(mpidr) | ICC_CTLR_EL1,
    )?;
    regs.push((
        KVM_REG_ARM64_SYSREG_U64 | ICC_CTLR_EL1,
        ctlr & ICC_CTLR_FIXED_FIELDS,
    ));
    let mut gic = [0u32; 3];
    for (word, offset) in gic.iter_mut().zip([GICD_TYPER, GICD_IIDR, GICD_TYPER2]) {
        *word = get_device_attr_u32(gic_fd, KVM_DEV_ARM_VGIC_GRP_DIST_REGS, offset)?;
    }
    Ok(encode(init, &mut ids, &mut regs, gic))
}

fn encode(init: &KvmVcpuInit, ids: &mut [u64], regs: &mut [(u64, u64)], gic: [u32; 3]) -> Vec<u8> {
    ids.sort_unstable();
    regs.sort_unstable_by_key(|&(id, _)| id);
    let mut out = Vec::with_capacity(52 + ids.len() * 8 + regs.len() * 16);
    out.extend_from_slice(&init.target.to_le_bytes());
    for word in init.features {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
    for &id in ids.iter() {
        out.extend_from_slice(&id.to_le_bytes());
    }
    out.extend_from_slice(&(regs.len() as u32).to_le_bytes());
    for &(id, value) in regs.iter() {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
    }
    for word in gic {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out
}

struct View<'a> {
    init: &'a [[u8; 4]],
    ids: &'a [u8],
    regs: &'a [[[u8; 8]; 2]],
    gic: [u32; 3],
}

fn decode(bytes: &[u8]) -> Result<View<'_>, PlatformError> {
    let mut r = Reader::new(bytes);
    let init = r.read_exact(32)?.as_chunks::<4>().0;
    let count = r.read_u32()? as usize;
    let ids = r.read_exact(count * 8)?;
    let count = r.read_u32()? as usize;
    let (words, _) = r.read_exact(count * 16)?.as_chunks::<8>();
    let (regs, _) = words.as_chunks::<2>();
    let gic = [r.read_u32()?, r.read_u32()?, r.read_u32()?];
    r.finish()?;
    Ok(View {
        init,
        ids,
        regs,
        gic,
    })
}

pub(super) fn compare(saved: &[u8], host: &[u8]) -> Result<(), MachineRestoreError> {
    if saved == host {
        return Ok(());
    }
    let saved = decode(saved)?;
    let host = decode(host)?;
    for (word, (a, b)) in saved.init.iter().zip(host.init).enumerate() {
        if a != b {
            return Err(MachineRestoreError::Mismatch(MachineMismatch::VcpuInit {
                word: word as u32,
                saved: u32::from_le_bytes(*a),
                host: u32::from_le_bytes(*b),
            }));
        }
    }
    let saved_ids = saved.regs.iter().map(|r| r[0]);
    let host_ids = host.regs.iter().map(|r| r[0]);
    if saved.ids != host.ids || !saved_ids.eq(host_ids) {
        return Err(MachineRestoreError::Mismatch(MachineMismatch::RegisterList));
    }
    for (a, b) in saved.regs.iter().zip(host.regs) {
        if a[1] != b[1] {
            return Err(MachineRestoreError::Mismatch(MachineMismatch::Register {
                id: u64::from_le_bytes(a[0]),
                saved: u64::from_le_bytes(a[1]),
                host: u64::from_le_bytes(b[1]),
            }));
        }
    }
    for (i, register) in ["GICD_TYPER", "GICD_IIDR", "GICD_TYPER2"]
        .into_iter()
        .enumerate()
    {
        if saved.gic[i] != host.gic[i] {
            return Err(MachineRestoreError::Mismatch(MachineMismatch::Gic {
                register,
                saved: saved.gic[i],
                host: host.gic[i],
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_sorts_ids_and_pairs() {
        let init = KvmVcpuInit {
            target: 0x1234_5678,
            features: [1, 2, 3, 4, 5, 6, 7],
        };
        let id = 1 << 40;
        let view = encode(
            &init,
            &mut [id, 7],
            &mut [(id, 1 << 32), (7, 9)],
            [10, 11, 12],
        );
        let words = [
            0x1234_5678u32,
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            2,
            7,
            0,
            0,
            0x100,
            2,
            7,
            0,
            9,
            0,
            0,
            0x100,
            0,
            1,
            10,
            11,
            12,
        ];
        assert_eq!(
            view,
            words
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>()
        );
        assert_eq!(compare(&view, &view), Ok(()));
    }

    #[test]
    fn first_difference() {
        let init = KvmVcpuInit::default();
        let host = encode(&init, &mut [1], &mut [(1, 12), (2, 13)], [14, 15, 16]);
        let mut saved = host.clone();
        let gic = |register, host: u32| MachineMismatch::Gic {
            register,
            saved: host ^ 1,
            host,
        };
        let reg = |id, host: u64| MachineMismatch::Register {
            id,
            saved: host ^ 1,
            host,
        };
        let init_word = |word| MachineMismatch::VcpuInit {
            word,
            saved: 1,
            host: 0,
        };
        for (offset, mismatch) in [
            (88, gic("GICD_TYPER2", 16)),
            (84, gic("GICD_IIDR", 15)),
            (80, gic("GICD_TYPER", 14)),
            (72, reg(2, 13)),
            (56, reg(1, 12)),
            (64, MachineMismatch::RegisterList),
            (28, init_word(7)),
            (0, init_word(0)),
        ] {
            saved[offset] ^= 1;
            assert_eq!(
                compare(&saved, &host),
                Err(MachineRestoreError::Mismatch(mismatch))
            );
        }

        for shorter in [
            encode(&init, &mut [], &mut [(1, 12), (2, 13)], [14, 15, 16]),
            encode(&init, &mut [1], &mut [(1, 12)], [14, 15, 16]),
        ] {
            assert_eq!(
                compare(&shorter, &host),
                Err(MachineRestoreError::Mismatch(MachineMismatch::RegisterList))
            );
        }
    }

    #[test]
    fn malformed_views_are_refused() {
        let view = encode(&KvmVcpuInit::default(), &mut [1], &mut [(1, 2)], [3, 4, 5]);
        let invalid = Err(MachineRestoreError::Platform(
            PlatformError::InvalidArgument,
        ));
        for end in 0..view.len() {
            assert_eq!(compare(&view[..end], &view), invalid);
        }
        for offset in [32, 44] {
            let mut overrun = view.clone();
            overrun[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_eq!(compare(&overrun, &view), invalid);
        }
        let mut trailing = view.clone();
        trailing.push(0);
        assert_eq!(compare(&view, &trailing), invalid);
    }
}
