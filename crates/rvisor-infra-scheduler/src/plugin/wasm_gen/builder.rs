pub(super) const VALTYPE_I32: u8 = 0x7F;
pub(super) const VALTYPE_I64: u8 = 0x7E;

fn push_u32_leb(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn push_i32_leb(out: &mut Vec<u8>, mut val: i32) {
    loop {
        let byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_i64_leb(out: &mut Vec<u8>, mut val: i64) {
    loop {
        let byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_section(module: &mut Vec<u8>, id: u8, payload: &[u8]) {
    module.push(id);
    push_u32_leb(module, payload.len() as u32);
    module.extend_from_slice(payload);
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    push_u32_leb(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
}

/// Minimal WebAssembly 1.0 function body builder with typed instruction helpers.
pub(super) struct FnBuilder {
    pub(super) code: Vec<u8>,
}

impl FnBuilder {
    pub(super) fn new() -> Self {
        Self {
            code: Vec::with_capacity(2048),
        }
    }

    pub(super) fn unreachable(&mut self) {
        self.code.push(0x00);
    }
    pub(super) fn block(&mut self) {
        self.code.extend_from_slice(&[0x02, 0x40]);
    }
    pub(super) fn loop_(&mut self) {
        self.code.extend_from_slice(&[0x03, 0x40]);
    }
    pub(super) fn if_(&mut self) {
        self.code.extend_from_slice(&[0x04, 0x40]);
    }
    pub(super) fn else_(&mut self) {
        self.code.push(0x05);
    }
    pub(super) fn end(&mut self) {
        self.code.push(0x0B);
    }
    pub(super) fn br(&mut self, depth: u32) {
        self.code.push(0x0C);
        push_u32_leb(&mut self.code, depth);
    }
    pub(super) fn br_if(&mut self, depth: u32) {
        self.code.push(0x0D);
        push_u32_leb(&mut self.code, depth);
    }
    pub(super) fn local_get(&mut self, idx: u32) {
        self.code.push(0x20);
        push_u32_leb(&mut self.code, idx);
    }
    pub(super) fn local_set(&mut self, idx: u32) {
        self.code.push(0x21);
        push_u32_leb(&mut self.code, idx);
    }
    pub(super) fn local_tee(&mut self, idx: u32) {
        self.code.push(0x22);
        push_u32_leb(&mut self.code, idx);
    }
    pub(super) fn i32_load(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x28);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    pub(super) fn i64_load(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x29);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    pub(super) fn i32_store(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x36);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    pub(super) fn i64_store(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x37);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    pub(super) fn memory_grow(&mut self) {
        self.code.extend_from_slice(&[0x40, 0x00]);
    }
    pub(super) fn i32_const(&mut self, val: i32) {
        self.code.push(0x41);
        push_i32_leb(&mut self.code, val);
    }
    pub(super) fn i64_const(&mut self, val: i64) {
        self.code.push(0x42);
        push_i64_leb(&mut self.code, val);
    }
    pub(super) fn i32_eqz(&mut self) {
        self.code.push(0x45);
    }
    pub(super) fn i32_eq(&mut self) {
        self.code.push(0x46);
    }
    pub(super) fn i32_ne(&mut self) {
        self.code.push(0x47);
    }
    pub(super) fn i32_lt_u(&mut self) {
        self.code.push(0x49);
    }
    pub(super) fn i32_gt_u(&mut self) {
        self.code.push(0x4B);
    }
    pub(super) fn i32_ge_u(&mut self) {
        self.code.push(0x4F);
    }
    pub(super) fn i64_eqz(&mut self) {
        self.code.push(0x50);
    }
    pub(super) fn i64_eq(&mut self) {
        self.code.push(0x51);
    }
    pub(super) fn i64_lt_u(&mut self) {
        self.code.push(0x54);
    }
    pub(super) fn i64_gt_s(&mut self) {
        self.code.push(0x55);
    }
    pub(super) fn i64_gt_u(&mut self) {
        self.code.push(0x56);
    }
    pub(super) fn i32_add(&mut self) {
        self.code.push(0x6A);
    }
    pub(super) fn i32_sub(&mut self) {
        self.code.push(0x6B);
    }
    pub(super) fn i32_mul(&mut self) {
        self.code.push(0x6C);
    }
    pub(super) fn i32_and(&mut self) {
        self.code.push(0x71);
    }
    pub(super) fn i32_shl(&mut self) {
        self.code.push(0x74);
    }
    pub(super) fn i32_shr_u(&mut self) {
        self.code.push(0x76);
    }
    pub(super) fn i64_add(&mut self) {
        self.code.push(0x7C);
    }
    pub(super) fn i64_sub(&mut self) {
        self.code.push(0x7D);
    }
    pub(super) fn i64_mul(&mut self) {
        self.code.push(0x7E);
    }
    pub(super) fn i64_div_u(&mut self) {
        self.code.push(0x80);
    }
    pub(super) fn i64_rem_u(&mut self) {
        self.code.push(0x82);
    }
    pub(super) fn i64_and(&mut self) {
        self.code.push(0x83);
    }
    pub(super) fn i64_or(&mut self) {
        self.code.push(0x84);
    }
    pub(super) fn i64_xor(&mut self) {
        self.code.push(0x85);
    }
    pub(super) fn i64_shl(&mut self) {
        self.code.push(0x86);
    }
    pub(super) fn i64_shr_u(&mut self) {
        self.code.push(0x88);
    }
    pub(super) fn i32_wrap_i64(&mut self) {
        self.code.push(0xA7);
    }
    pub(super) fn i64_extend_i32_u(&mut self) {
        self.code.push(0xAD);
    }
}

/// Assemble a complete WebAssembly module exporting `"memory"` and
/// `place(requests, workers, reserved, excluded, seed, out, trace) -> i32`.
pub(super) fn assemble_place_module(
    init_pages: u32,
    max_pages: Option<u32>,
    local_groups: &[(u32, u8)],
    body_instructions: &[u8],
) -> Vec<u8> {
    let mut module = Vec::with_capacity(body_instructions.len() + 128);
    // Magic + version 1
    module.extend_from_slice(b"\0asm\x01\x00\x00\x00");

    // Section 1: Type section — 1 func type: (i32, i32, i32, i32, i64, i32, i32) -> (i32)
    let type_sec = [
        1u8,  // 1 type
        0x60, // func
        7,    // 7 params
        VALTYPE_I32,
        VALTYPE_I32,
        VALTYPE_I32,
        VALTYPE_I32,
        VALTYPE_I64,
        VALTYPE_I32,
        VALTYPE_I32,
        1, // 1 result
        VALTYPE_I32,
    ];
    push_section(&mut module, 1, &type_sec);

    // Section 3: Function section — func 0 uses type 0
    push_section(&mut module, 3, &[1, 0]);

    // Section 5: Memory section — 1 memory
    let mut mem_sec = Vec::new();
    push_u32_leb(&mut mem_sec, 1);
    if let Some(max) = max_pages {
        mem_sec.push(0x01); // has max
        push_u32_leb(&mut mem_sec, init_pages);
        push_u32_leb(&mut mem_sec, max);
    } else {
        mem_sec.push(0x00); // unbounded (host StoreLimits still enforces 4 MiB!)
        push_u32_leb(&mut mem_sec, init_pages);
    }
    push_section(&mut module, 5, &mem_sec);

    // Section 7: Export section — export "memory" (mem 0) and "place" (func 0)
    let mut exp_sec = Vec::new();
    push_u32_leb(&mut exp_sec, 2);
    push_name(&mut exp_sec, "memory");
    exp_sec.push(0x02); // memory
    push_u32_leb(&mut exp_sec, 0);
    push_name(&mut exp_sec, "place");
    exp_sec.push(0x00); // func
    push_u32_leb(&mut exp_sec, 0);
    push_section(&mut module, 7, &exp_sec);

    // Section 10: Code section — 1 function body
    let mut func_body = Vec::with_capacity(body_instructions.len() + 32);
    push_u32_leb(&mut func_body, local_groups.len() as u32);
    for &(count, ty) in local_groups {
        push_u32_leb(&mut func_body, count);
        func_body.push(ty);
    }
    func_body.extend_from_slice(body_instructions);
    func_body.push(0x0B); // function end

    let mut code_sec = Vec::with_capacity(func_body.len() + 8);
    push_u32_leb(&mut code_sec, 1);
    push_u32_leb(&mut code_sec, func_body.len() as u32);
    code_sec.extend_from_slice(&func_body);
    push_section(&mut module, 10, &code_sec);

    module
}
