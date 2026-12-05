use std::collections::BTreeMap;

use super::super::super::sys::KvmMpState;
use super::super::machine_state::{DecodedState, DecodedVcpuState, SavedReg};
use super::super::uapi::{
    GICD_CTLR, GICD_ICACTIVER, GICD_ICENABLER, GICD_ICPENDR, GICD_IIDR, GICD_IROUTER,
    GICD_ISACTIVER, GICD_ISENABLER, GICD_ISPENDR, GICR_CTLR, GICR_ICACTIVER0, GICR_ICENABLER0,
    GICR_ICPENDR0, GICR_ISACTIVER0, GICR_ISENABLER0, GICR_ISPENDR0, GICR_PROPBASER,
    ICC_IGRPEN0_EL1, ICC_IGRPEN1_EL1, KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
    KVM_DEV_ARM_VGIC_GRP_DIST_REGS, KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
    KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT,
    KVM_REG_ARM_COPROC_DEMUX, KVM_REG_ARM_COPROC_FW, KVM_REG_ARM_COPROC_SHIFT,
    KVM_REG_ARM_PTIMER_CNT, KVM_REG_ARM_PTIMER_CTL, KVM_REG_ARM_PTIMER_CVAL, KVM_REG_ARM_TIMER_CNT,
    KVM_REG_ARM_TIMER_CTL, KVM_REG_ARM_TIMER_CVAL, KVM_REG_ARM64, KVM_REG_ARM64_CORE_PC,
    KVM_REG_ARM64_CORE_X0, KVM_REG_ARM64_SYSREG_MPIDR_EL1, KVM_REG_SIZE_U64,
    VGIC_LEVEL_INFO_LINE_LEVEL, arm64_sys_reg,
};
use super::super::vgic_state::{
    GicCpuSysregsState, GicDistState, GicLineLevelsState, GicRedistState, REDIST_PRIO_REGS,
    SPI_CFG_REGS, SPI_PRIO_REGS, SPI_ROUTER_REGS, SPI_WORDS,
};
use super::*;

const MIDR_EL1: u64 = arm64_sys_reg(3, 0, 0, 0, 0);
const ID_AA64PFR0_EL1: u64 = arm64_sys_reg(3, 0, 0, 4, 0);
const CTR_EL0: u64 = arm64_sys_reg(3, 3, 0, 0, 1);
const TPIDR_EL1: u64 = arm64_sys_reg(3, 0, 13, 0, 4);
const FW_REG_0: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM_COPROC_FW << KVM_REG_ARM_COPROC_SHIFT);
const DEMUX_REG_0: u64 =
    KVM_REG_ARM64 | KVM_REG_SIZE_U64 | (KVM_REG_ARM_COPROC_DEMUX << KVM_REG_ARM_COPROC_SHIFT);

#[derive(Clone, Debug, Eq, PartialEq)]
enum Op {
    ClearNisv(usize),
    SetReg {
        vcpu: usize,
        id: u64,
        val: Vec<u8>,
    },
    SetEvents {
        vcpu: usize,
        serror: u8,
        ext_dabt: u8,
    },
    SetMpState {
        vcpu: usize,
        mp_state: u32,
    },
    GicSetU32 {
        group: u32,
        attr: u64,
        val: u32,
    },
    GicSetU64 {
        group: u32,
        attr: u64,
        val: u64,
    },
}

/// Separate wrapper pair that shares one chronological `ops` log across both
/// `VcpuRollbackOps` and `GicDeviceOps`.
struct SplitMock {
    reg_lists: Vec<Vec<u64>>,
    live_regs: Vec<BTreeMap<u64, Vec<u8>>>,
    live_events: Vec<KvmVcpuEvents>,
    live_gic_u32: BTreeMap<(u32, u64), u32>,
    ops: std::rc::Rc<std::cell::RefCell<Vec<Op>>>,
}

struct SharedVcpus {
    reg_lists: Vec<Vec<u64>>,
    live_regs: Vec<BTreeMap<u64, Vec<u8>>>,
    live_events: Vec<KvmVcpuEvents>,
    ops: std::rc::Rc<std::cell::RefCell<Vec<Op>>>,
}

struct SharedGic {
    live_gic_u32: BTreeMap<(u32, u64), u32>,
    ops: std::rc::Rc<std::cell::RefCell<Vec<Op>>>,
}

impl SplitMock {
    fn into_parts(
        self,
    ) -> (
        SharedVcpus,
        SharedGic,
        std::rc::Rc<std::cell::RefCell<Vec<Op>>>,
    ) {
        let ops = std::rc::Rc::clone(&self.ops);
        (
            SharedVcpus {
                reg_lists: self.reg_lists,
                live_regs: self.live_regs,
                live_events: self.live_events,
                ops: std::rc::Rc::clone(&self.ops),
            },
            SharedGic {
                live_gic_u32: self.live_gic_u32,
                ops: self.ops,
            },
            ops,
        )
    }
}

impl VcpuRollbackOps for SharedVcpus {
    fn get_reg_list(&mut self, vcpu_idx: usize) -> Result<Vec<u64>, PlatformError> {
        Ok(self.reg_lists[vcpu_idx].clone())
    }

    fn get_reg_bytes(
        &mut self,
        vcpu_idx: usize,
        id: u64,
        size: usize,
    ) -> Result<Vec<u8>, PlatformError> {
        let bytes = self.live_regs[vcpu_idx]
            .get(&id)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)?;
        if bytes.len() != size {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(bytes)
    }

    fn set_reg_bytes(
        &mut self,
        vcpu_idx: usize,
        id: u64,
        bytes: &[u8],
    ) -> Result<(), PlatformError> {
        self.ops.borrow_mut().push(Op::SetReg {
            vcpu: vcpu_idx,
            id,
            val: bytes.to_vec(),
        });
        Ok(())
    }

    fn set_reg_u64(&mut self, vcpu_idx: usize, id: u64, val: u64) -> Result<(), PlatformError> {
        self.set_reg_bytes(vcpu_idx, id, &val.to_le_bytes())
    }

    fn get_vcpu_events(&mut self, vcpu_idx: usize) -> Result<KvmVcpuEvents, PlatformError> {
        Ok(self.live_events[vcpu_idx])
    }

    fn set_vcpu_events(
        &mut self,
        vcpu_idx: usize,
        events: &KvmVcpuEvents,
    ) -> Result<(), PlatformError> {
        self.ops.borrow_mut().push(Op::SetEvents {
            vcpu: vcpu_idx,
            serror: events.serror_pending,
            ext_dabt: events.ext_dabt_pending,
        });
        Ok(())
    }

    fn set_mp_state(&mut self, vcpu_idx: usize, mp: &KvmMpState) -> Result<(), PlatformError> {
        self.ops.borrow_mut().push(Op::SetMpState {
            vcpu: vcpu_idx,
            mp_state: mp.mp_state,
        });
        Ok(())
    }

    fn clear_nisv(&mut self, vcpu_idx: usize) {
        self.ops.borrow_mut().push(Op::ClearNisv(vcpu_idx));
    }
}

impl GicDeviceOps for SharedGic {
    fn get_u32(&mut self, group: u32, attr: u64) -> Result<u32, PlatformError> {
        Ok(self.live_gic_u32.get(&(group, attr)).copied().unwrap_or(0))
    }

    fn set_u32(&mut self, group: u32, attr: u64, val: u32) -> Result<(), PlatformError> {
        self.ops
            .borrow_mut()
            .push(Op::GicSetU32 { group, attr, val });
        Ok(())
    }

    fn set_u64(&mut self, group: u32, attr: u64, val: u64) -> Result<(), PlatformError> {
        self.ops
            .borrow_mut()
            .push(Op::GicSetU64 { group, attr, val });
        Ok(())
    }
}

fn reg_u64(id: u64, val: u64) -> SavedReg {
    SavedReg {
        id,
        value: val.to_le_bytes().to_vec(),
    }
}

fn sample_two_vcpu_fixture() -> (SplitMock, DecodedState, [u64; 2]) {
    let mpidrs = [vgic_attr_mpidr(0), vgic_attr_mpidr(1)];
    let mut reg_lists = Vec::new();
    let mut live_regs = Vec::new();
    let mut decoded_vcpus = Vec::new();

    for idx in 0..2u64 {
        let regs = vec![
            reg_u64(MIDR_EL1, 0x410f_d490),
            reg_u64(ID_AA64PFR0_EL1, 0x0000_0000_0000_0011),
            reg_u64(KVM_REG_ARM64_SYSREG_MPIDR_EL1, idx),
            reg_u64(CNTFRQ_EL0, 24_000_000),
            reg_u64(DCZID_EL0, 0x4),
            reg_u64(FW_REG_0, 0x10002),
            reg_u64(KVM_REG_ARM64_CORE_X0, 0x1111 + idx),
            reg_u64(KVM_REG_ARM64_CORE_PC, 0x4000_0000 + idx * 0x100),
            reg_u64(TPIDR_EL1, 0xdead_0000 + idx),
            reg_u64(KVM_REG_ARM_TIMER_CNT, 1000 + idx),
            reg_u64(KVM_REG_ARM_PTIMER_CNT, 2000 + idx),
            reg_u64(KVM_REG_ARM_TIMER_CVAL, 5000 + idx),
            reg_u64(KVM_REG_ARM_PTIMER_CVAL, 6000 + idx),
            reg_u64(KVM_REG_ARM_TIMER_CTL, 1),
            reg_u64(KVM_REG_ARM_PTIMER_CTL, 0),
        ];
        reg_lists.push(regs.iter().map(|r| r.id).collect());
        let mut live_map = BTreeMap::new();
        for r in &regs {
            live_map.insert(r.id, r.value.clone());
        }
        // Mutate live GPR/sysreg values to simulate post-snapshot execution.
        live_map.insert(KVM_REG_ARM64_CORE_X0, 0x9999u64.to_le_bytes().to_vec());
        live_regs.push(live_map);

        let mut events = KvmVcpuEvents::default();
        if idx == 1 {
            // vCPU 1 had a saved pending external data abort to inject.
            events.ext_dabt_pending = 1;
        }
        decoded_vcpus.push(DecodedVcpuState {
            mp_state: KvmMpState {
                mp_state: idx as u32,
            },
            events,
            regs,
        });
    }

    let mut dist = GicDistState {
        iidr: 0x0400_043b,
        ctlr: 0x37,
        statusr: 0,
        igroupr: [0xffff_ffff; SPI_WORDS],
        isenabler: [0; SPI_WORDS],
        ispendr: [0; SPI_WORDS],
        isactiver: [0; SPI_WORDS],
        ipriorityr: [0xa0a0_a0a0; SPI_PRIO_REGS],
        icfgr: [0; SPI_CFG_REGS],
        irouter: [0; SPI_ROUTER_REGS],
    };
    dist.isenabler[0] = 0b101;
    dist.ispendr[0] = 0b001;
    // Non-zero upper 32 bits (including Aff3) verify 64-bit GICD_IROUTER writes use u32 pairs.
    dist.irouter[0] = 0x0000_00ab_00cd_ef01;

    let make_redist = |isenabler0: u32, ispendr0: u32| GicRedistState {
        ctlr: 0,
        statusr: 0,
        waker: 0,
        propbaser: 0,
        pendbaser: 0,
        igroupr0: 0xffff_ffff,
        isenabler0,
        ispendr0,
        isactiver0: 0,
        ipriorityr: [0xa0a0_a0a0; REDIST_PRIO_REGS],
        icfgr0: 0,
        icfgr1: 0,
    };

    let make_cpu = |igrpen1: u64| GicCpuSysregsState {
        sre: 0x7,
        ctlr: 0x400, // pri_bits = 5 -> 1 AP register
        igrpen0: 0,
        igrpen1,
        pmr: 0xf8,
        bpr0: 0,
        bpr1: 0,
        ap0r: vec![0],
        ap1r: vec![0],
    };

    let mut live_gic_u32 = BTreeMap::new();
    live_gic_u32.insert((KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IIDR), dist.iidr);
    // vCPU 0 live PROPBASER is 0 (must skip write); vCPU 1 live PROPBASER is non-zero (must reset to 0).
    live_gic_u32.insert(
        (KVM_DEV_ARM_VGIC_GRP_REDIST_REGS, mpidrs[1] | GICR_PROPBASER),
        0x0000_1000,
    );

    let decoded = DecodedState {
        vcpus: decoded_vcpus,
        gic_dist: dist,
        gic_redists: vec![make_redist(0x0800_0000, 0), make_redist(0x4000_0000, 0)],
        gic_cpu_sysregs: vec![make_cpu(1), make_cpu(1)],
        gic_line_levels: GicLineLevelsState {
            ppi_levels: vec![0x0800_0000, 0],
            spi_levels: {
                let mut s = [0u32; SPI_WORDS];
                s[0] = 0b001;
                s
            },
        },
    };

    let mock = SplitMock {
        reg_lists,
        live_regs,
        live_events: vec![KvmVcpuEvents::default(), KvmVcpuEvents::default()],
        live_gic_u32,
        ops: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
    };
    (mock, decoded, mpidrs)
}

#[test]
fn classify_rollback_reg_separates_timers_immutables_and_mutables() {
    for (pos, &id) in DEFERRED_TIMER_REGS.iter().enumerate() {
        assert_eq!(
            classify_rollback_reg(id),
            RollbackRegAction::DeferredTimer(pos)
        );
    }
    for id in [
        MIDR_EL1,
        ID_AA64PFR0_EL1,
        CTR_EL0,
        KVM_REG_ARM64_SYSREG_MPIDR_EL1,
        CNTFRQ_EL0,
        DCZID_EL0,
        FW_REG_0,
        DEMUX_REG_0,
    ] {
        assert_eq!(
            classify_rollback_reg(id),
            RollbackRegAction::VerifyImmutable,
            "expected immutable classification for {id:#x}"
        );
    }
    for id in [KVM_REG_ARM64_CORE_X0, KVM_REG_ARM64_CORE_PC, TPIDR_EL1] {
        assert_eq!(
            classify_rollback_reg(id),
            RollbackRegAction::Write,
            "expected mutable Write classification for {id:#x}"
        );
    }
}

#[test]
fn vcpu_events_rollback_compatibility_enforces_unclearable_exceptions() {
    let clean = KvmVcpuEvents::default();
    let serror_a = KvmVcpuEvents {
        serror_pending: 1,
        serror_has_esr: 1,
        serror_esr: 0x0011_2233,
        ..Default::default()
    };
    let serror_b = KvmVcpuEvents {
        serror_pending: 1,
        serror_has_esr: 1,
        serror_esr: 0x0044_5566,
        ..Default::default()
    };
    let serror_no_esr = KvmVcpuEvents {
        serror_pending: 1,
        serror_has_esr: 0,
        serror_esr: 0xdead_beef, // ignored when has_esr == 0
        ..Default::default()
    };
    let ext_dabt = KvmVcpuEvents {
        ext_dabt_pending: 1,
        ..Default::default()
    };

    // Clean live can roll back to anything.
    assert_eq!(
        check_vcpu_events_rollback_compatible(&clean, &clean),
        Ok(())
    );
    assert_eq!(
        check_vcpu_events_rollback_compatible(&clean, &serror_a),
        Ok(())
    );
    assert_eq!(
        check_vcpu_events_rollback_compatible(&clean, &ext_dabt),
        Ok(())
    );
    // Identical pending exception is compatible.
    assert_eq!(
        check_vcpu_events_rollback_compatible(&serror_a, &serror_a),
        Ok(())
    );
    assert!(vcpu_events_equal(&serror_a, &serror_a));
    assert!(vcpu_events_equal(
        &serror_no_esr,
        &KvmVcpuEvents {
            serror_pending: 1,
            serror_has_esr: 0,
            serror_esr: 0,
            ..Default::default()
        }
    ));
    assert_eq!(
        check_vcpu_events_rollback_compatible(&ext_dabt, &ext_dabt),
        Ok(())
    );

    // Un-clearable live exceptions must be refused fail-closed.
    assert_eq!(
        check_vcpu_events_rollback_compatible(&serror_a, &clean),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        check_vcpu_events_rollback_compatible(&serror_a, &serror_b),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        check_vcpu_events_rollback_compatible(&serror_a, &serror_no_esr),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        check_vcpu_events_rollback_compatible(&ext_dabt, &clean),
        Err(PlatformError::InvalidArgument)
    );
}

#[test]
fn execute_rollback_smp_enforces_four_pass_ordering_and_vgic_w1c_reset() {
    let (mock, decoded, mpidrs) = sample_two_vcpu_fixture();
    let (mut vcpus, mut gic, ops_rc) = mock.into_parts();

    execute_rollback_with(&mut vcpus, &mut gic, &mpidrs, &decoded).expect("execute_rollback_with");
    let ops = ops_rc.borrow();

    // 1. Immutable registers must NEVER be written via set_reg_bytes.
    for op in ops.iter() {
        if let Op::SetReg { id, .. } = *op {
            assert_ne!(
                classify_rollback_reg(id),
                RollbackRegAction::VerifyImmutable,
                "immutable register {id:#x} was written during rollback"
            );
        }
    }

    // 2. Pass 1 quiesces nisv, timers, and ICC_IGRPEN0/1 on BOTH vCPUs before any Pass 2 write.
    let first_pass2 = ops
        .iter()
        .position(|op| {
            matches!(
                op,
                Op::SetReg { id, .. } if classify_rollback_reg(*id) == RollbackRegAction::Write
            )
        })
        .expect("Pass 2 mutable register write");
    let pass1 = &ops[..first_pass2];
    for (idx, &mpidr) in mpidrs.iter().enumerate() {
        assert!(pass1.contains(&Op::ClearNisv(idx)));
        assert!(pass1.contains(&Op::SetReg {
            vcpu: idx,
            id: KVM_REG_ARM_TIMER_CTL,
            val: 0u64.to_le_bytes().to_vec(),
        }));
        assert!(pass1.contains(&Op::SetReg {
            vcpu: idx,
            id: KVM_REG_ARM_PTIMER_CTL,
            val: 0u64.to_le_bytes().to_vec(),
        }));
        assert!(pass1.contains(&Op::GicSetU64 {
            group: KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            attr: mpidr | ICC_IGRPEN0_EL1,
            val: 0,
        }));
        assert!(pass1.contains(&Op::GicSetU64 {
            group: KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
            attr: mpidr | ICC_IGRPEN1_EL1,
            val: 0,
        }));
    }

    // 3. Pass 2 skips redundant SetEvents on vCPU 0 (live == saved) and writes SetEvents on vCPU 1.
    assert!(
        !ops.iter()
            .any(|op| matches!(op, Op::SetEvents { vcpu: 0, .. }))
    );
    assert!(ops.contains(&Op::SetEvents {
        vcpu: 1,
        serror: 0,
        ext_dabt: 1,
    }));
    assert!(ops.contains(&Op::SetMpState {
        vcpu: 0,
        mp_state: 0,
    }));
    assert!(ops.contains(&Op::SetMpState {
        vcpu: 1,
        mp_state: 1,
    }));

    // 4. Pass 3 restores timers in strict VM-wide phases: CNT (all vCPUs) -> CVAL -> CTL.
    let pos_after_pass1 = |pred: &dyn Fn(&Op) -> bool| -> usize {
        ops[first_pass2..]
            .iter()
            .position(pred)
            .map(|p| p + first_pass2)
            .expect("expected op after Pass 1")
    };
    let last_cnt = [0, 1]
        .into_iter()
        .flat_map(|v| [KVM_REG_ARM_TIMER_CNT, KVM_REG_ARM_PTIMER_CNT].map(move |id| (v, id)))
        .map(|(v, id)| {
            pos_after_pass1(
                &move |op| matches!(op, Op::SetReg { vcpu, id: r, .. } if *vcpu == v && *r == id),
            )
        })
        .max()
        .unwrap();
    let first_cval = [0, 1]
        .into_iter()
        .flat_map(|v| [KVM_REG_ARM_TIMER_CVAL, KVM_REG_ARM_PTIMER_CVAL].map(move |id| (v, id)))
        .map(|(v, id)| {
            pos_after_pass1(
                &move |op| matches!(op, Op::SetReg { vcpu, id: r, .. } if *vcpu == v && *r == id),
            )
        })
        .min()
        .unwrap();
    let last_cval = [0, 1]
        .into_iter()
        .flat_map(|v| [KVM_REG_ARM_TIMER_CVAL, KVM_REG_ARM_PTIMER_CVAL].map(move |id| (v, id)))
        .map(|(v, id)| {
            pos_after_pass1(
                &move |op| matches!(op, Op::SetReg { vcpu, id: r, .. } if *vcpu == v && *r == id),
            )
        })
        .max()
        .unwrap();
    let first_ctl = [0, 1]
        .into_iter()
        .flat_map(|v| [KVM_REG_ARM_TIMER_CTL, KVM_REG_ARM_PTIMER_CTL].map(move |id| (v, id)))
        .map(|(v, id)| {
            pos_after_pass1(
                &move |op| matches!(op, Op::SetReg { vcpu, id: r, .. } if *vcpu == v && *r == id),
            )
        })
        .min()
        .unwrap();
    let last_ctl = [0, 1]
        .into_iter()
        .flat_map(|v| [KVM_REG_ARM_TIMER_CTL, KVM_REG_ARM_PTIMER_CTL].map(move |id| (v, id)))
        .map(|(v, id)| {
            pos_after_pass1(
                &move |op| matches!(op, Op::SetReg { vcpu, id: r, .. } if *vcpu == v && *r == id),
            )
        })
        .max()
        .unwrap();
    assert!(
        last_cnt < first_cval,
        "all CNT writes must precede all CVAL writes"
    );
    assert!(
        last_cval < first_ctl,
        "all CVAL writes must precede all CTL writes"
    );

    // 5. Pass 4 runs after Pass 3: GICD_CTLR=0 -> W1C GICD_IC* -> SPI line zero -> GICD_CTLR=saved -> W1S GICD_IS*.
    let gicd_disable = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_CTLR,
            val: 0,
        }
    });
    assert!(
        last_ctl < gicd_disable,
        "Pass 4 vGIC reset must follow Pass 3 timers"
    );

    let gicd_w1c_en = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_ICENABLER + 4,
            val: u32::MAX,
        }
    });
    let gicd_w1c_pend = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_ICPENDR + 4,
            val: u32::MAX,
        }
    });
    let gicd_w1c_act = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_ICACTIVER + 4,
            val: u32::MAX,
        }
    });
    let gicd_restore_ctlr = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_CTLR,
            val: 0x37,
        }
    });
    let gicd_w1s_en = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_ISENABLER + 4,
            val: 0b101,
        }
    });
    let gicd_w1s_pend = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_ISPENDR + 4,
            val: 0b001,
        }
    });
    let gicd_w1s_act = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: GICD_ISACTIVER + 4,
            val: 0,
        }
    });
    assert!(gicd_disable < gicd_w1c_en);
    assert!(gicd_w1c_en < gicd_w1c_pend);
    assert!(gicd_w1c_pend < gicd_w1c_act);
    assert!(gicd_w1c_act < gicd_restore_ctlr);
    assert!(gicd_restore_ctlr < gicd_w1s_en);
    assert!(gicd_w1s_en < gicd_w1s_pend);
    assert!(gicd_w1s_pend < gicd_w1s_act);

    // 5b. 64-bit GICD_IROUTER must be written as two 32-bit attributes (never set_u64 on DIST_REGS).
    let irouter0_off = GICD_IROUTER + 32 * 8;
    let irouter0_lo = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: irouter0_off,
            val: 0x00cd_ef01,
        }
    });
    let irouter0_hi = pos_after_pass1(&|op| {
        *op == Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
            attr: irouter0_off + 4,
            val: 0x0000_00ab,
        }
    });
    assert!(
        gicd_w1c_act < irouter0_lo && irouter0_lo < irouter0_hi && irouter0_hi < gicd_restore_ctlr
    );
    assert!(
        !ops.iter().any(|op| matches!(
            op,
            Op::GicSetU64 {
                group: KVM_DEV_ARM_VGIC_GRP_DIST_REGS,
                ..
            }
        )),
        "KVM_DEV_ARM_VGIC_GRP_DIST_REGS only accepts 32-bit attribute accesses"
    );

    // 6. Redistributors: W1C GICR_IC*0 before W1S GICR_IS*0; PROPBASER skipped on vCPU 0, written on vCPU 1.
    for &mpidr in &mpidrs {
        let r_dis = pos_after_pass1(&move |op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                attr: mpidr | GICR_CTLR,
                val: 0,
            }
        });
        let r_w1c = pos_after_pass1(&move |op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                attr: mpidr | GICR_ICENABLER0,
                val: u32::MAX,
            }
        });
        let r_w1c_p = pos_after_pass1(&move |op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                attr: mpidr | GICR_ICPENDR0,
                val: u32::MAX,
            }
        });
        let r_w1c_a = pos_after_pass1(&move |op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                attr: mpidr | GICR_ICACTIVER0,
                val: u32::MAX,
            }
        });
        let r_w1s = pos_after_pass1(&move |op| {
            matches!(
                op,
                Op::GicSetU32 {
                    group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                    attr,
                    ..
                } if *attr == (mpidr | GICR_ISENABLER0)
            )
        });
        let r_w1s_p = pos_after_pass1(&move |op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                attr: mpidr | GICR_ISPENDR0,
                val: 0,
            }
        });
        let r_w1s_a = pos_after_pass1(&move |op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
                attr: mpidr | GICR_ISACTIVER0,
                val: 0,
            }
        });
        assert!(r_dis < r_w1c && r_w1c < r_w1c_p && r_w1c_p < r_w1c_a);
        assert!(r_w1c_a < r_w1s && r_w1s < r_w1s_p && r_w1s_p < r_w1s_a);
    }
    assert!(!ops.iter().any(|op| matches!(
        op,
        Op::GicSetU32 {
            group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
            attr,
            ..
        } if *attr == (mpidrs[0] | GICR_PROPBASER)
    )));
    assert!(ops.contains(&Op::GicSetU32 {
        group: KVM_DEV_ARM_VGIC_GRP_REDIST_REGS,
        attr: mpidrs[1] | GICR_PROPBASER,
        val: 0,
    }));

    // 7. Final authoritative PPI + SPI line levels are written at the very end after ICC_IGRPEN1 restore.
    let last_cpu_igrpen1 = ops
        .iter()
        .rposition(|op| {
            *op == Op::GicSetU64 {
                group: KVM_DEV_ARM_VGIC_GRP_CPU_SYSREGS,
                attr: mpidrs[1] | ICC_IGRPEN1_EL1,
                val: 1,
            }
        })
        .expect("final vCPU 1 ICC_IGRPEN1 restore");
    let info = VGIC_LEVEL_INFO_LINE_LEVEL << KVM_DEV_ARM_VGIC_LINE_LEVEL_INFO_SHIFT;
    let final_ppi0 = ops
        .iter()
        .rposition(|op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
                attr: mpidrs[0] | info,
                val: 0x0800_0000,
            }
        })
        .expect("final PPI 0 line level");
    let final_spi0 = ops
        .iter()
        .rposition(|op| {
            *op == Op::GicSetU32 {
                group: KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO,
                attr: mpidrs[0] | info | 32,
                val: 0b001,
            }
        })
        .expect("final SPI 0 line level");
    assert!(last_cpu_igrpen1 < final_ppi0);
    assert!(final_ppi0 < final_spi0);
}

#[test]
fn preflight_failures_abort_with_zero_writes() {
    // 1. GICD_IIDR mismatch.
    {
        let (mut mock, decoded, mpidrs) = sample_two_vcpu_fixture();
        mock.live_gic_u32
            .insert((KVM_DEV_ARM_VGIC_GRP_DIST_REGS, GICD_IIDR), 0xbad0_0001);
        let (mut vcpus, mut gic, ops) = mock.into_parts();
        assert_eq!(
            execute_rollback_with(&mut vcpus, &mut gic, &mpidrs, &decoded),
            Err(PlatformError::InvalidArgument)
        );
        assert!(
            ops.borrow().is_empty(),
            "GICD_IIDR mismatch must perform zero writes"
        );
    }

    // 2. Register list mismatch on secondary vCPU.
    {
        let (mut mock, decoded, mpidrs) = sample_two_vcpu_fixture();
        mock.reg_lists[1].pop();
        let (mut vcpus, mut gic, ops) = mock.into_parts();
        assert_eq!(
            execute_rollback_with(&mut vcpus, &mut gic, &mpidrs, &decoded),
            Err(PlatformError::InvalidArgument)
        );
        assert!(
            ops.borrow().is_empty(),
            "reg list mismatch must perform zero writes"
        );
    }

    // 3. Immutable MIDR_EL1 value mismatch.
    {
        let (mut mock, decoded, mpidrs) = sample_two_vcpu_fixture();
        mock.live_regs[0].insert(MIDR_EL1, 0x410f_d491u64.to_le_bytes().to_vec());
        let (mut vcpus, mut gic, ops) = mock.into_parts();
        assert_eq!(
            execute_rollback_with(&mut vcpus, &mut gic, &mpidrs, &decoded),
            Err(PlatformError::InvalidArgument)
        );
        assert!(
            ops.borrow().is_empty(),
            "MIDR_EL1 mismatch must perform zero writes"
        );
    }

    // 4. Immutable MPIDR_EL1 mismatch.
    {
        let (mut mock, decoded, mpidrs) = sample_two_vcpu_fixture();
        mock.live_regs[1].insert(
            KVM_REG_ARM64_SYSREG_MPIDR_EL1,
            0x2u64.to_le_bytes().to_vec(),
        );
        let (mut vcpus, mut gic, ops) = mock.into_parts();
        assert_eq!(
            execute_rollback_with(&mut vcpus, &mut gic, &mpidrs, &decoded),
            Err(PlatformError::InvalidArgument)
        );
        assert!(
            ops.borrow().is_empty(),
            "MPIDR_EL1 mismatch must perform zero writes"
        );
    }

    // 5. Un-clearable live SError on vCPU 0.
    {
        let (mut mock, decoded, mpidrs) = sample_two_vcpu_fixture();
        mock.live_events[0].serror_pending = 1;
        let (mut vcpus, mut gic, ops) = mock.into_parts();
        assert_eq!(
            execute_rollback_with(&mut vcpus, &mut gic, &mpidrs, &decoded),
            Err(PlatformError::InvalidArgument)
        );
        assert!(
            ops.borrow().is_empty(),
            "live SError must perform zero writes"
        );
    }

    // 6. Mismatched mpidr_attrs slice length.
    {
        let (mock, decoded, mpidrs) = sample_two_vcpu_fixture();
        let (mut vcpus, mut gic, ops) = mock.into_parts();
        assert_eq!(
            execute_rollback_with(&mut vcpus, &mut gic, &mpidrs[..1], &decoded),
            Err(PlatformError::InvalidArgument)
        );
        assert!(ops.borrow().is_empty());
    }
}
