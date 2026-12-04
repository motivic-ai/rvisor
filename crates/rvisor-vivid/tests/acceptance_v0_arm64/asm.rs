pub(crate) const IMAGE_HEADER_SIZE: usize = 64;
pub(crate) const IMAGE_MAGIC: u32 = 0x644d_5241; // "ARM\x64"

// PSCI 0.2 function IDs (ARM DEN0022D).
pub(crate) const PSCI_CPU_OFF: u32 = 0x8400_0002;
pub(crate) const PSCI_SYSTEM_OFF: u32 = 0x8400_0008;
pub(crate) const PSCI_SYSTEM_RESET: u32 = 0x8400_0009;
pub(crate) const PSCI_CPU_ON_64: u32 = 0xc400_0003;

pub(crate) const COND_EQ: u32 = 0x0;
pub(crate) const COND_NE: u32 = 0x1;
pub(crate) const COND_HS: u32 = 0x2;

// ---------------------------------------------------------------------------
// Hand-assembled AArch64 flat `Image` builder
// ---------------------------------------------------------------------------

pub(crate) struct Asm64(Vec<u32>);

impl Asm64 {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn pos(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn emit(&mut self, insn: u32) {
        self.0.push(insn);
    }

    pub(crate) fn words(&self) -> &[u32] {
        &self.0
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.0.len() * 4);
        for &w in &self.0 {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out
    }

    // `b #offset_words`
    pub(crate) fn b_rel(offset_words: i32) -> u32 {
        0x1400_0000 | ((offset_words as u32) & 0x03ff_ffff)
    }

    // `b.<cond> #offset_words`
    pub(crate) fn b_cond_rel(cond: u32, offset_words: i32) -> u32 {
        0x5400_0000 | (((offset_words as u32) & 0x7_ffff) << 5) | (cond & 0xf)
    }

    pub(crate) fn b_placeholder(&mut self) -> usize {
        let idx = self.pos();
        self.emit(Self::b_rel(0));
        idx
    }

    pub(crate) fn patch_b(&mut self, idx: usize, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = Self::b_rel(diff);
    }

    pub(crate) fn b_back(&mut self, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(Self::b_rel(diff));
    }

    pub(crate) fn b_cond_placeholder(&mut self, cond: u32) -> usize {
        let idx = self.pos();
        self.emit(Self::b_cond_rel(cond, 0));
        idx
    }

    pub(crate) fn patch_b_cond(&mut self, idx: usize, cond: u32, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = Self::b_cond_rel(cond, diff);
    }

    pub(crate) fn b_cond_back(&mut self, cond: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(Self::b_cond_rel(cond, diff));
    }

    // `cbz xt, #offset_words`
    pub(crate) fn cbz_x_placeholder(&mut self, rt: u32) -> usize {
        let idx = self.pos();
        self.emit(0xb400_0000 | (rt & 31));
        idx
    }

    pub(crate) fn patch_cbz_x(&mut self, idx: usize, rt: u32, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = 0xb400_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31);
    }

    // `cbnz xt, #offset_words`
    pub(crate) fn cbnz_x_placeholder(&mut self, rt: u32) -> usize {
        let idx = self.pos();
        self.emit(0xb500_0000 | (rt & 31));
        idx
    }

    pub(crate) fn patch_cbnz_x(&mut self, idx: usize, rt: u32, target: usize) {
        let diff = (target as isize - idx as isize) as i32;
        self.0[idx] = 0xb500_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31);
    }

    // `cbz wt, target` (backwards)
    pub(crate) fn cbz_w_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0x3400_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `cbnz wt, target` (backwards)
    pub(crate) fn cbnz_w_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0x3500_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `cbz xt, target` (backwards)
    pub(crate) fn cbz_x_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0xb400_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `cbnz xt, target` (backwards)
    pub(crate) fn cbnz_x_back(&mut self, rt: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0xb500_0000 | (((diff as u32) & 0x7_ffff) << 5) | (rt & 31));
    }

    // `tbnz wt, #bit, target` (backwards)
    pub(crate) fn tbnz_w_back(&mut self, rt: u32, bit: u32, target: usize) {
        let diff = (target as isize - self.pos() as isize) as i32;
        self.emit(0x3700_0000 | ((bit & 31) << 19) | (((diff as u32) & 0x3fff) << 5) | (rt & 31));
    }

    // `movz xd, #imm16, lsl #(hw*16)`
    pub(crate) fn movz_x(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0xd280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // `movk xd, #imm16, lsl #(hw*16)`
    pub(crate) fn movk_x(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0xf280_0000 | ((hw & 3) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // `movz wd, #imm16, lsl #(hw*16)`
    pub(crate) fn movz_w(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0x5280_0000 | ((hw & 1) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // `movk wd, #imm16, lsl #(hw*16)`
    pub(crate) fn movk_w(&mut self, rd: u32, imm16: u16, hw: u32) {
        self.emit(0x7280_0000 | ((hw & 1) << 21) | (u32::from(imm16) << 5) | (rd & 31));
    }

    // Materialize a 64-bit immediate into `xd` using `movz` + `movk`.
    pub(crate) fn mov_u64(&mut self, rd: u32, val: u64) {
        self.movz_x(rd, (val & 0xffff) as u16, 0);
        for hw in 1..4u32 {
            let chunk = ((val >> (hw * 16)) & 0xffff) as u16;
            if chunk != 0 {
                self.movk_x(rd, chunk, hw);
            }
        }
    }

    // Materialize a 32-bit immediate into `wd` (zero-extending to `xd`).
    pub(crate) fn mov_u32(&mut self, rd: u32, val: u32) {
        self.movz_w(rd, (val & 0xffff) as u16, 0);
        let hi = (val >> 16) as u16;
        if hi != 0 {
            self.movk_w(rd, hi, 1);
        }
    }

    // `mov xd, xm` (`orr xd, xzr, xm`)
    pub(crate) fn mov_x(&mut self, rd: u32, rm: u32) {
        self.emit(0xaa00_03e0 | ((rm & 31) << 16) | (rd & 31));
    }

    pub(crate) fn svc0(&mut self) {
        self.emit(0xd400_0001); // svc #0
    }

    // `hvc #0`
    pub(crate) fn hvc0(&mut self) {
        self.emit(0xd400_0002);
    }

    // `strb wt, [xn, #imm12]`
    pub(crate) fn strb(&mut self, rt: u32, rn: u32, imm12: u32) {
        self.emit(0x3900_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldrb wt, [xn, #imm12]`
    pub(crate) fn ldrb(&mut self, rt: u32, rn: u32, imm12: u32) {
        self.emit(0x3940_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldrb wt, [xn], #imm9`
    pub(crate) fn ldrb_post(&mut self, rt: u32, rn: u32, imm9: i32) {
        self.emit(0x3840_0400 | (((imm9 as u32) & 0x1ff) << 12) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldrb wt, [xn, xm]`
    pub(crate) fn ldrb_reg(&mut self, rt: u32, rn: u32, rm: u32) {
        self.emit(0x3860_6800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
    }

    // `strb wt, [xn], #imm9`
    pub(crate) fn strb_post(&mut self, rt: u32, rn: u32, imm9: i32) {
        self.emit(0x3800_0400 | (((imm9 as u32) & 0x1ff) << 12) | ((rn & 31) << 5) | (rt & 31));
    }

    // `strh wt, [xn, xm]`
    pub(crate) fn strh_reg(&mut self, rt: u32, rn: u32, rm: u32) {
        self.emit(0x7820_6800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr wt, [xn, #byte_off]` (byte_off multiple of 4)
    pub(crate) fn ldr_w(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(4));
        self.emit(0xb940_0000 | (((byte_off / 4) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `str wt, [xn, #byte_off]` (byte_off multiple of 4)
    pub(crate) fn str_w(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(4));
        self.emit(0xb900_0000 | (((byte_off / 4) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr xt, [xn, #byte_off]` (byte_off multiple of 8)
    pub(crate) fn ldr_x(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(8));
        self.emit(0xf940_0000 | (((byte_off / 8) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldr xt, [xn, xm]`
    pub(crate) fn ldr_x_reg(&mut self, rt: u32, rn: u32, rm: u32) {
        self.emit(0xf860_6800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rt & 31));
    }

    // `str xt, [xn, #byte_off]` (byte_off multiple of 8)
    pub(crate) fn str_x(&mut self, rt: u32, rn: u32, byte_off: u32) {
        assert!(byte_off.is_multiple_of(8));
        self.emit(0xf900_0000 | (((byte_off / 8) & 0xfff) << 10) | ((rn & 31) << 5) | (rt & 31));
    }

    // `stp xt1, xt2, [sp, #-16]!`
    pub(crate) fn stp_sp_push(&mut self, rt1: u32, rt2: u32) {
        self.emit(0xa9bf_0000 | ((rt2 & 31) << 10) | (31 << 5) | (rt1 & 31));
    }

    // `ldp xt1, xt2, [sp], #16`
    pub(crate) fn ldp_sp_pop(&mut self, rt1: u32, rt2: u32) {
        self.emit(0xa8c1_0000 | ((rt2 & 31) << 10) | (31 << 5) | (rt1 & 31));
    }

    // `ldr xt, [xn], #imm9` (post-index load with writeback: ESR_EL2.ISV == 0 -> VmExit::Nisv)
    pub(crate) fn ldr_x_post(&mut self, rt: u32, rn: u32, imm9: i32) {
        self.emit(0xf840_0400 | (((imm9 as u32) & 0x1ff) << 12) | ((rn & 31) << 5) | (rt & 31));
    }

    // `stlrb wt, [xn]`
    pub(crate) fn stlrb(&mut self, rt: u32, rn: u32) {
        self.emit(0x089f_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldarb wt, [xn]`
    pub(crate) fn ldarb(&mut self, rt: u32, rn: u32) {
        self.emit(0x08df_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `stlr xt, [xn]`
    pub(crate) fn stlr_x(&mut self, rt: u32, rn: u32) {
        self.emit(0xc89f_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `ldarh wt, [xn]`
    pub(crate) fn ldarh(&mut self, rt: u32, rn: u32) {
        self.emit(0x48df_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `stlrh wt, [xn]`
    pub(crate) fn stlrh(&mut self, rt: u32, rn: u32) {
        self.emit(0x489f_fc00 | ((rn & 31) << 5) | (rt & 31));
    }

    // `rev wd, wn` (32-bit byte swap)
    pub(crate) fn rev_w(&mut self, rd: u32, rn: u32) {
        self.emit(0x5ac0_0800 | ((rn & 31) << 5) | (rd & 31));
    }

    // `add xd, xn, #imm12`
    pub(crate) fn add_x_imm(&mut self, rd: u32, rn: u32, imm12: u32) {
        self.emit(0x9100_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rd & 31));
    }

    // `add xd, xn, xm`
    pub(crate) fn add_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8b00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `add wd, wn, #imm12`
    pub(crate) fn add_w_imm(&mut self, rd: u32, rn: u32, imm12: u32) {
        self.emit(0x1100_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rd & 31));
    }

    // `sub xd, xn, #imm12`
    pub(crate) fn sub_x_imm(&mut self, rd: u32, rn: u32, imm12: u32) {
        self.emit(0xd100_0000 | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5) | (rd & 31));
    }

    // `cmp xn, xm` (`subs xzr, xn, xm`)
    pub(crate) fn cmp_x_reg(&mut self, rn: u32, rm: u32) {
        self.emit(0xeb00_001f | ((rm & 31) << 16) | ((rn & 31) << 5));
    }

    // `cmp wn, wm` (`subs wzr, wn, wm`)
    pub(crate) fn cmp_w_reg(&mut self, rn: u32, rm: u32) {
        self.emit(0x6b00_001f | ((rm & 31) << 16) | ((rn & 31) << 5));
    }

    // `cmp wn, #imm12` (`subs wzr, wn, #imm12`)
    pub(crate) fn cmp_w_imm(&mut self, rn: u32, imm12: u32) {
        self.emit(0x7100_001f | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5));
    }

    // `cmn xn, #imm12` (`adds xzr, xn, #imm12`)
    pub(crate) fn cmn_x_imm(&mut self, rn: u32, imm12: u32) {
        self.emit(0xb100_001f | ((imm12 & 0xfff) << 10) | ((rn & 31) << 5));
    }

    // `and xd, xn, xm`
    pub(crate) fn and_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8a00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `bic xd, xn, xm`
    pub(crate) fn bic_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x8a20_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `bic wd, wn, wm`
    pub(crate) fn bic_w_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x0a20_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `orr xd, xn, xm`
    pub(crate) fn orr_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xaa00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `eor xd, xn, xm`
    pub(crate) fn eor_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0xca00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `mul xd, xn, xm` (`madd xd, xn, xm, xzr`)
    pub(crate) fn mul_x(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x9b00_7c00 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `tst wn, wm` (`ands wzr, wn, wm`)
    pub(crate) fn tst_w_reg(&mut self, rn: u32, rm: u32) {
        self.emit(0x6a00_001f | ((rm & 31) << 16) | ((rn & 31) << 5));
    }

    // `lsr xd, xn, xm` (`lsrv`)
    pub(crate) fn lsr_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x9ac0_2400 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `lsl xd, xn, xm` (`lslv`)
    pub(crate) fn lsl_x_reg(&mut self, rd: u32, rn: u32, rm: u32) {
        self.emit(0x9ac0_2000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31));
    }

    // `msr vbar_el1, xt`
    pub(crate) fn msr_vbar_el1(&mut self, rt: u32) {
        self.emit(0xd518_c000 | (rt & 31));
    }

    // `mrs xt, esr_el1`
    pub(crate) fn mrs_esr_el1(&mut self, rt: u32) {
        self.emit(0xd538_5200 | (rt & 31));
    }

    // `mrs xt, far_el1`
    pub(crate) fn mrs_far_el1(&mut self, rt: u32) {
        self.emit(0xd538_6000 | (rt & 31));
    }

    // `mrs xt, mpidr_el1`
    pub(crate) fn mrs_mpidr_el1(&mut self, rt: u32) {
        self.emit(0xd538_00a0 | (rt & 31));
    }

    // `isb`
    pub(crate) fn isb(&mut self) {
        self.emit(0xd503_3fdf);
    }

    // `dsb sy`
    pub(crate) fn dsb_sy(&mut self) {
        self.emit(0xd503_3f9f);
    }

    // `msr daifset, #imm4`
    pub(crate) fn msr_daifset(&mut self, imm4: u32) {
        self.emit(0xd503_40df | ((imm4 & 0xf) << 8));
    }

    // `msr daifclr, #imm4`
    pub(crate) fn msr_daifclr(&mut self, imm4: u32) {
        self.emit(0xd503_40ff | ((imm4 & 0xf) << 8));
    }

    // `msr icc_sre_el1, xt` (`S3_0_C12_C12_5`)
    pub(crate) fn msr_icc_sre_el1(&mut self, rt: u32) {
        self.emit(0xd518_cca0 | (rt & 31));
    }

    // `msr icc_pmr_el1, xt` (`S3_0_C4_C6_0`)
    pub(crate) fn msr_icc_pmr_el1(&mut self, rt: u32) {
        self.emit(0xd518_4600 | (rt & 31));
    }

    // `msr icc_igrpen1_el1, xt` (`S3_0_C12_C12_7`)
    pub(crate) fn msr_icc_igrpen1_el1(&mut self, rt: u32) {
        self.emit(0xd518_cce0 | (rt & 31));
    }

    // `mrs xt, icc_iar1_el1` (`S3_0_C12_C12_0`)
    pub(crate) fn mrs_icc_iar1_el1(&mut self, rt: u32) {
        self.emit(0xd538_cc00 | (rt & 31));
    }

    // `msr icc_eoir1_el1, xt` (`S3_0_C12_C12_1`)
    pub(crate) fn msr_icc_eoir1_el1(&mut self, rt: u32) {
        self.emit(0xd518_cc20 | (rt & 31));
    }

    // `eret`
    pub(crate) fn eret(&mut self) {
        self.emit(0xd69f_03e0);
    }

    // Emits a string to the 8250 THR at `[uart_reg]`, using `scratch_reg` for bytes.
    pub(crate) fn emit_uart_str(&mut self, uart_reg: u32, scratch_reg: u32, s: &[u8]) {
        for &b in s {
            self.movz_w(scratch_reg, u16::from(b), 0); // movz w<scratch>, #b
            self.strb(scratch_reg, uart_reg, 0); // strb w<scratch>, [x<uart>, #0]
        }
    }

    // Emits a polled-LSR string to the 8250 THR at `[uart_reg]`.
    pub(crate) fn emit_uart_polled_str(
        &mut self,
        uart_reg: u32,
        byte_reg: u32,
        lsr_reg: u32,
        mask_reg: u32,
        s: &[u8],
    ) {
        self.movz_w(mask_reg, 0x20, 0); // movz w<mask>, #UART_LSR_THRE (0x20)
        for &b in s {
            let poll = self.pos();
            self.ldrb(lsr_reg, uart_reg, 5); // ldrb w<lsr>, [x<uart>, #5] (LSR)
            self.tst_w_reg(lsr_reg, mask_reg); // tst w<lsr>, w<mask>
            self.b_cond_back(COND_EQ, poll); // b.eq poll
            self.movz_w(byte_reg, u16::from(b), 0); // movz w<byte>, #b
            self.strb(byte_reg, uart_reg, 0); // strb w<byte>, [x<uart>, #0] (THR)
        }
    }

    // Invokes PSCI `SYSTEM_OFF` (`0x8400_0008`) via `hvc #0`, then `b .`.
    pub(crate) fn emit_psci_system_off(&mut self) {
        self.mov_u32(0, PSCI_SYSTEM_OFF); // mov w0, #0x84000008
        self.hvc0(); // hvc #0
        self.emit(Self::b_rel(0)); // b .
    }

    // Invokes PSCI `SYSTEM_RESET` (`0x8400_0009`) via `hvc #0`, then `b .`.
    pub(crate) fn emit_psci_system_reset(&mut self) {
        self.mov_u32(0, PSCI_SYSTEM_RESET); // mov w0, #0x84000009
        self.hvc0(); // hvc #0
        self.emit(Self::b_rel(0)); // b .
    }

    // Invokes PSCI `CPU_OFF` (`0x8400_0002`) via `hvc #0`, then `b .`.
    pub(crate) fn emit_psci_cpu_off(&mut self) {
        self.mov_u32(0, PSCI_CPU_OFF); // mov w0, #0x84000002
        self.hvc0(); // hvc #0
        self.emit(Self::b_rel(0)); // b .
    }
}

pub(crate) fn build_arm64_image(
    text_offset: u64,
    image_size: u64,
    flags: u64,
    code: &[u32],
    extras: &[(usize, &[u8])],
) -> Vec<u8> {
    let mut file_len = IMAGE_HEADER_SIZE + code.len() * 4;
    for &(off, data) in extras {
        file_len = file_len.max(off + data.len());
    }
    let mut img = vec![0u8; file_len];
    // code0: `b +0x40` (+16 words) jumps over the 64-byte header to `code[0]`.
    img[0..4].copy_from_slice(&Asm64::b_rel(16).to_le_bytes());
    img[8..16].copy_from_slice(&text_offset.to_le_bytes());
    img[16..24].copy_from_slice(&image_size.to_le_bytes());
    img[24..32].copy_from_slice(&flags.to_le_bytes());
    img[56..60].copy_from_slice(&IMAGE_MAGIC.to_le_bytes());

    for (i, &w) in code.iter().enumerate() {
        let off = IMAGE_HEADER_SIZE + i * 4;
        img[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    for &(off, data) in extras {
        img[off..off + data.len()].copy_from_slice(data);
    }
    img
}
