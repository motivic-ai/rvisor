//! In-place arm64 KVM vCPU, GICv3, and ARM generic-timer reset & restore path
//! for Wave 4 Vivid `Rollback` (`#3163`).
//!
//! Unlike cold [`super::machine_state::restore`] (which requires a freshly built
//! VM whose vCPUs have never entered `KVM_RUN`), in-place rollback operates on a
//! **paused, settled** live VM while preserving the KVM VM fd, vCPU fds, vGICv3
//! device fd, irqfd/ioeventfd bindings, and host network/tunnel handles:
//!
//! 1. **Pre-flight validation (zero mutation on failure):**
//!    - Verifies `machine_view::compare`, settled vCPU state (`!has_run || is_settled`),
//!      `RVAC0002` config equality, and order-insensitive register-list equality.
//!    - Verifies every immutable identification / firmware / demux register matches
//!      its live value byte-for-byte without writing it (Linux 6.6+ returns `-EBUSY`
//!      when `KVM_SET_ONE_REG` targets ID/FW registers after `KVM_RUN`).
//!    - Rejects un-clearable live pending SError / external data-abort events
//!      (`KVM_SET_VCPU_EVENTS` with `0` does not clear a latched exception).
//! 2. **Pass 1 (quiesce timers & CPU interrupt delivery across all vCPUs):**
//!    - Clears host-side `nisv` latches, disables `CNTV_CTL_EL0` and `CNTP_CTL_EL0`
//!      (`0`) on all vCPUs, and disables `ICC_IGRPEN0_EL1` / `ICC_IGRPEN1_EL1` (`0`)
//!      so no stale post-snapshot timer or interrupt fires mid-reset.
//! 3. **Pass 2 (mutable vCPU registers, events, MP state):**
//!    - Restores all non-timer, non-immutable vCPU registers, applies
//!      `KVM_SET_VCPU_EVENTS` when `live != saved`, and restores `KVM_SET_MP_STATE`.
//! 4. **Pass 3 (VM-wide synchronized ARM generic timers):**
//!    - Writes `CNTV_CNT`/`CNTP_CNT` across all vCPUs while all timers remain
//!      disabled, then `CVAL` across all vCPUs, then `CTL` across all vCPUs.
//! 5. **Pass 4 (full vGICv3 W1C reset + restore):**
//!    - Resets distributor and redistributors via W1C `GICD_IC{ENABLER,PENDR,ACTIVER}`
//!      and `GICR_IC{ENABLER0,PENDR0,ACTIVER0}` + line-level zeroes before restoring
//!      saved config, `CTLR`, W1S enable/pending/active bits, CPU sysregs, and final
//!      authoritative line levels.

use core::ffi::c_long;
use std::os::fd::RawFd;

use rvisor_kernel_core::PlatformError;

use super::super::machine::{Machine, MachineArch, MachineRestoreError, VcpuGuard};
use super::super::sys::{KVM_SET_MP_STATE, KvmMpState, errno_to_platform_error, kvm_ioctl};
use super::machine::Arm64;
use super::machine_state::{
    DEFERRED_TIMER_REGS, DecodedState, decode_state, get_one_reg_bytes, get_one_reg_u64,
    get_reg_list, reg_lists_match, set_one_reg_bytes, set_one_reg_u64,
};
use super::machine_view;
use super::uapi::{
    KVM_GET_VCPU_EVENTS, KVM_REG_ARM_PTIMER_CTL, KVM_REG_ARM_TIMER_CTL,
    KVM_REG_ARM64_SYSREG_MPIDR_EL1, KVM_REG_SIZE_MASK, KVM_REG_SIZE_U64, KVM_SET_VCPU_EVENTS,
    KvmVcpuEvents, arm64_sys_reg,
};
use super::vgic_rollback::{
    GicDeviceOps, KvmGicOps, disable_gic_cpu_enables_with, reset_and_write_gic_dist_with,
    reset_and_write_gic_redist_with, verify_gic_dist_iidr_with, write_gic_cpu_sysregs_with,
    write_gic_line_levels_with,
};
use super::vgic_state::vgic_attr_mpidr;

/// How one saved arm64 KVM register is handled during in-place rollback.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum RollbackRegAction {
    /// Immutable identification, firmware, or cache-demux register: verified equal
    /// against live state in pre-flight and never written via `KVM_SET_ONE_REG`.
    VerifyImmutable,
    /// One of the 6 [`DEFERRED_TIMER_REGS`] (`0..2` = `CNT`, `2..4` = `CVAL`, `4..6` = `CTL`).
    DeferredTimer(usize),
    /// Mutable architectural vCPU register written in Pass 2.
    Write,
}

const CNTFRQ_EL0: u64 = arm64_sys_reg(3, 3, 14, 0, 0);
const DCZID_EL0: u64 = arm64_sys_reg(3, 3, 0, 0, 7);

/// Classify a register ID for in-place rollback.
pub(super) fn classify_rollback_reg(id: u64) -> RollbackRegAction {
    if let Some(pos) = DEFERRED_TIMER_REGS.iter().position(|&t| t == id) {
        return RollbackRegAction::DeferredTimer(pos);
    }
    let norm = (id & !KVM_REG_SIZE_MASK) | KVM_REG_SIZE_U64;
    if machine_view::identification_reg(id)
        || matches!(
            norm,
            KVM_REG_ARM64_SYSREG_MPIDR_EL1 | CNTFRQ_EL0 | DCZID_EL0
        )
    {
        return RollbackRegAction::VerifyImmutable;
    }
    RollbackRegAction::Write
}

/// Returns `true` iff `a` and `b` represent the same arm64 pending exception state.
pub(super) fn vcpu_events_equal(a: &KvmVcpuEvents, b: &KvmVcpuEvents) -> bool {
    a.serror_pending == b.serror_pending
        && a.serror_has_esr == b.serror_has_esr
        && a.ext_dabt_pending == b.ext_dabt_pending
        && (a.serror_has_esr == 0 || a.serror_esr == b.serror_esr)
}

/// Verify that live vCPU pending exception events can be rolled back to `saved`.
///
/// Linux arm64 `KVM_SET_VCPU_EVENTS` can inject a pending SError or external data
/// abort, but passing `0` leaves an already-latched exception intact rather than
/// clearing it. Refuse fail-closed if the live vCPU carries an un-clearable
/// exception that `saved` does not expect.
pub(super) fn check_vcpu_events_rollback_compatible(
    live: &KvmVcpuEvents,
    saved: &KvmVcpuEvents,
) -> Result<(), PlatformError> {
    if live.serror_pending != 0 {
        if saved.serror_pending == 0 {
            return Err(PlatformError::InvalidArgument);
        }
        if live.serror_has_esr != saved.serror_has_esr
            || (live.serror_has_esr != 0 && live.serror_esr != saved.serror_esr)
        {
            return Err(PlatformError::InvalidArgument);
        }
    }
    if live.ext_dabt_pending != 0 && saved.ext_dabt_pending == 0 {
        return Err(PlatformError::InvalidArgument);
    }
    Ok(())
}

/// Abstract per-vCPU KVM state operations shared by live rollback and
/// deterministic unit tests.
pub(super) trait VcpuRollbackOps {
    fn get_reg_list(&mut self, vcpu_idx: usize) -> Result<Vec<u64>, PlatformError>;
    fn get_reg_bytes(
        &mut self,
        vcpu_idx: usize,
        id: u64,
        size: usize,
    ) -> Result<Vec<u8>, PlatformError>;
    fn set_reg_bytes(
        &mut self,
        vcpu_idx: usize,
        id: u64,
        bytes: &[u8],
    ) -> Result<(), PlatformError>;
    fn set_reg_u64(&mut self, vcpu_idx: usize, id: u64, val: u64) -> Result<(), PlatformError>;
    fn get_vcpu_events(&mut self, vcpu_idx: usize) -> Result<KvmVcpuEvents, PlatformError>;
    fn set_vcpu_events(
        &mut self,
        vcpu_idx: usize,
        events: &KvmVcpuEvents,
    ) -> Result<(), PlatformError>;
    fn set_mp_state(&mut self, vcpu_idx: usize, mp: &KvmMpState) -> Result<(), PlatformError>;
    fn clear_nisv(&mut self, vcpu_idx: usize);
}

struct KvmVcpuOps<'a, 'b> {
    guards: &'b mut [VcpuGuard<'a>],
}

impl KvmVcpuOps<'_, '_> {
    #[inline]
    fn fd(&self, vcpu_idx: usize) -> RawFd {
        self.guards[vcpu_idx].as_raw_fd()
    }
}

impl VcpuRollbackOps for KvmVcpuOps<'_, '_> {
    fn get_reg_list(&mut self, vcpu_idx: usize) -> Result<Vec<u64>, PlatformError> {
        get_reg_list(self.fd(vcpu_idx))
    }

    fn get_reg_bytes(
        &mut self,
        vcpu_idx: usize,
        id: u64,
        size: usize,
    ) -> Result<Vec<u8>, PlatformError> {
        get_one_reg_bytes(self.fd(vcpu_idx), id, size)
    }

    fn set_reg_bytes(
        &mut self,
        vcpu_idx: usize,
        id: u64,
        bytes: &[u8],
    ) -> Result<(), PlatformError> {
        set_one_reg_bytes(self.fd(vcpu_idx), id, bytes)
    }

    fn set_reg_u64(&mut self, vcpu_idx: usize, id: u64, val: u64) -> Result<(), PlatformError> {
        set_one_reg_u64(self.fd(vcpu_idx), id, val)
    }

    fn get_vcpu_events(&mut self, vcpu_idx: usize) -> Result<KvmVcpuEvents, PlatformError> {
        let mut events = KvmVcpuEvents::default();
        kvm_ioctl(
            self.fd(vcpu_idx),
            KVM_GET_VCPU_EVENTS,
            (&raw mut events) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(events)
    }

    fn set_vcpu_events(
        &mut self,
        vcpu_idx: usize,
        events: &KvmVcpuEvents,
    ) -> Result<(), PlatformError> {
        kvm_ioctl(
            self.fd(vcpu_idx),
            KVM_SET_VCPU_EVENTS,
            (&raw const *events) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    fn set_mp_state(&mut self, vcpu_idx: usize, mp: &KvmMpState) -> Result<(), PlatformError> {
        kvm_ioctl(
            self.fd(vcpu_idx),
            KVM_SET_MP_STATE,
            (&raw const *mp) as c_long,
        )
        .map_err(errno_to_platform_error)?;
        Ok(())
    }

    fn clear_nisv(&mut self, vcpu_idx: usize) {
        self.guards[vcpu_idx].clear_nisv();
    }
}

/// Pre-flight validation for in-place rollback: performs read-only checks on every
/// vCPU and the vGICv3 distributor without mutating any live state. Returns live
/// `KvmVcpuEvents` per vCPU so execution can skip redundant `KVM_SET_VCPU_EVENTS` calls.
pub(super) fn validate_rollback_preflight<V: VcpuRollbackOps, G: GicDeviceOps>(
    vcpus: &mut V,
    gic: &mut G,
    decoded: &DecodedState,
) -> Result<Vec<KvmVcpuEvents>, PlatformError> {
    verify_gic_dist_iidr_with(gic, &decoded.gic_dist)?;
    let mut live_events_all = Vec::with_capacity(decoded.vcpus.len());
    for (idx, vcpu_state) in decoded.vcpus.iter().enumerate() {
        let dest_ids = vcpus.get_reg_list(idx)?;
        if !reg_lists_match(&vcpu_state.regs, dest_ids) {
            return Err(PlatformError::InvalidArgument);
        }
        for reg in &vcpu_state.regs {
            if classify_rollback_reg(reg.id) == RollbackRegAction::VerifyImmutable {
                let live_bytes = vcpus.get_reg_bytes(idx, reg.id, reg.value.len())?;
                if live_bytes != reg.value {
                    return Err(PlatformError::InvalidArgument);
                }
            }
        }
        let live_events = vcpus.get_vcpu_events(idx)?;
        check_vcpu_events_rollback_compatible(&live_events, &vcpu_state.events)?;
        live_events_all.push(live_events);
    }
    Ok(live_events_all)
}

/// Execute the 4-pass arm64 in-place rollback reset & restore sequence using
/// abstract vCPU and vGICv3 sinks (shared by live KVM and unit tests).
pub(super) fn execute_rollback_with<V: VcpuRollbackOps, G: GicDeviceOps>(
    vcpus: &mut V,
    gic: &mut G,
    mpidr_attrs: &[u64],
    decoded: &DecodedState,
) -> Result<(), PlatformError> {
    if decoded.vcpus.is_empty() || mpidr_attrs.len() != decoded.vcpus.len() {
        return Err(PlatformError::InvalidArgument);
    }

    // Pre-flight validation (zero writes if anything fails).
    let live_events = validate_rollback_preflight(vcpus, gic, decoded)?;

    // Collect deferred timer register slices per vCPU so Pass 1 and Pass 3 can
    // execute cleanly in VM-wide phases across all vCPUs.
    let mut deferred_all: Vec<[Option<&[u8]>; DEFERRED_TIMER_REGS.len()]> =
        vec![[None; DEFERRED_TIMER_REGS.len()]; decoded.vcpus.len()];
    for (idx, vcpu_state) in decoded.vcpus.iter().enumerate() {
        for reg in &vcpu_state.regs {
            if let RollbackRegAction::DeferredTimer(pos) = classify_rollback_reg(reg.id) {
                deferred_all[idx][pos] = Some(&reg.value);
            }
        }
    }

    // Pass 1: quiesce host latches, disable virtual/physical timers, and disable
    // CPU-interface interrupt group enables across ALL vCPUs before mutating state.
    for (idx, &mpidr_attr) in mpidr_attrs.iter().enumerate() {
        vcpus.clear_nisv(idx);
        if deferred_all[idx][4].is_some() {
            vcpus.set_reg_u64(idx, KVM_REG_ARM_TIMER_CTL, 0)?;
        }
        if deferred_all[idx][5].is_some() {
            vcpus.set_reg_u64(idx, KVM_REG_ARM_PTIMER_CTL, 0)?;
        }
        disable_gic_cpu_enables_with(gic, mpidr_attr)?;
    }

    // Pass 2: restore all mutable non-timer vCPU registers, pending events, and MP state.
    for (idx, vcpu_state) in decoded.vcpus.iter().enumerate() {
        for reg in &vcpu_state.regs {
            if classify_rollback_reg(reg.id) == RollbackRegAction::Write {
                vcpus.set_reg_bytes(idx, reg.id, &reg.value)?;
            }
        }
        if !vcpu_events_equal(&live_events[idx], &vcpu_state.events) {
            vcpus.set_vcpu_events(idx, &vcpu_state.events)?;
        }
        vcpus.set_mp_state(idx, &vcpu_state.mp_state)?;
    }

    // Pass 3: restore ARM generic timers in strict VM-wide phases across all vCPUs:
    //   phase 0 (indices 0..2): counters (`CNTV_CNT`, `CNTP_CNT`) while all CTL == 0
    //   phase 1 (indices 2..4): compare values (`CNTV_CVAL`, `CNTP_CVAL`)
    //   phase 2 (indices 4..6): control registers (`CNTV_CTL`, `CNTP_CTL`)
    for phase in [0..2, 2..4, 4..6] {
        for (idx, deferred) in deferred_all.iter().enumerate() {
            for pos in phase.clone() {
                if let Some(bytes) = deferred[pos] {
                    vcpus.set_reg_bytes(idx, DEFERRED_TIMER_REGS[pos], bytes)?;
                }
            }
        }
    }

    // Pass 4: full vGICv3 W1C reset + restore (distributor -> redistributors ->
    // CPU sysregs -> final authoritative PPI/SPI line levels).
    reset_and_write_gic_dist_with(gic, &decoded.gic_dist, mpidr_attrs[0])?;
    for (&mpidr_attr, redist) in mpidr_attrs.iter().zip(&decoded.gic_redists) {
        reset_and_write_gic_redist_with(gic, mpidr_attr, redist)?;
    }
    for (&mpidr_attr, cpu) in mpidr_attrs.iter().zip(&decoded.gic_cpu_sysregs) {
        write_gic_cpu_sysregs_with(gic, mpidr_attr, cpu)?;
    }
    write_gic_line_levels_with(gic, mpidr_attrs, &decoded.gic_line_levels)?;

    Ok(())
}

fn lock_settled_for_rollback<'a>(
    m: &'a Machine<Arm64>,
    state: &[u8],
) -> Result<(Vec<VcpuGuard<'a>>, DecodedState), PlatformError> {
    let mut guards = Vec::with_capacity(m.vcpus.len());
    for vcpu in &m.vcpus {
        guards.push(vcpu.lock()?);
    }
    for (vcpu, guard) in m.vcpus.iter().zip(&guards) {
        if vcpu.has_run() && !guard.is_settled() {
            return Err(PlatformError::InvalidArgument);
        }
    }
    if m.vcpus.is_empty() || m.vcpus.len() != m.config.1.len() {
        return Err(PlatformError::InvalidArgument);
    }

    let decoded = decode_state(state, &m.config)?;
    Ok((guards, decoded))
}

/// Validate `view` and `state` for in-place rollback onto a paused, settled
/// arm64 KVM machine without mutating any live VM state.
pub(super) fn prepare_rollback(
    m: &Machine<Arm64>,
    view: &[u8],
    state: &[u8],
) -> Result<(), MachineRestoreError> {
    machine_view::compare(view, Arm64::machine_view(m))?;
    let (mut guards, decoded) = lock_settled_for_rollback(m, state)?;
    let mut vcpu_ops = KvmVcpuOps {
        guards: &mut guards,
    };
    let mut gic_ops = KvmGicOps(m.irqchip.as_raw_fd());
    validate_rollback_preflight(&mut vcpu_ops, &mut gic_ops, &decoded)?;
    Ok(())
}

/// Reset and restore vCPU, GICv3, and ARM generic-timer state in place on a
/// paused, settled arm64 KVM machine.
///
/// An error after pre-flight validation leaves the machine partly reset; the
/// caller must tear it down rather than resuming.
pub(super) fn restore_state_in_place(
    m: &Machine<Arm64>,
    state: &[u8],
) -> Result<(), PlatformError> {
    let (mut guards, decoded) = lock_settled_for_rollback(m, state)?;
    let mut mpidr_attrs = Vec::with_capacity(guards.len());
    for guard in &guards {
        let mpidr = get_one_reg_u64(guard.as_raw_fd(), KVM_REG_ARM64_SYSREG_MPIDR_EL1)?;
        mpidr_attrs.push(vgic_attr_mpidr(mpidr));
    }

    let mut vcpu_ops = KvmVcpuOps {
        guards: &mut guards,
    };
    let mut gic_ops = KvmGicOps(m.irqchip.as_raw_fd());
    execute_rollback_with(&mut vcpu_ops, &mut gic_ops, &mpidr_attrs, &decoded)
}

#[cfg(test)]
#[path = "rollback_test.rs"]
mod tests;
