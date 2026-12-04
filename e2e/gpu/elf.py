"""Synthetic ELF64 driver-layer libraries and minimal static GPU probe/hold guests."""

from __future__ import annotations

import os
import struct

from .protocol import (
    ELF_EM_AARCH64,
    ELF_EM_X86_64,
    ELF_ET_DYN,
    ELF_ET_EXEC,
    SCRIPTED_DRIVER_VERSION,
    _host_arch_info,
)

# ---------------------------------------------------------------------------
# Synthetic ELF64 helpers (driver layer libraries + minimal static probe guest)
# ---------------------------------------------------------------------------


def _synthetic_elf64(e_type: int, e_machine: int, tag: bytes) -> bytes:
    """Build a minimal valid 64-byte ELF64 header plus distinguishing trailer."""
    hdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        e_type,
        e_machine,
        1,  # EV_CURRENT
        0,
        0,
        0,
        0,
        64,
        0,
        0,
        0,
        0,
        0,
    )
    return hdr + tag


def _stage_mock_driver_layer(
    layer_dir: str,
    driver_version: str = SCRIPTED_DRIVER_VERSION,
    *,
    include_checkpoint_helper: bool = True,
) -> dict[str, str]:
    """Stage a host-arch-matched mock NVIDIA driver layer matching `rvisor-warden-gpu::driver_layer`."""
    _, e_machine, multiarch, _ = _host_arch_info()
    lib_dir = os.path.join(layer_dir, "usr", "lib", multiarch)
    bin_dir = os.path.join(layer_dir, "usr", "bin")
    os.makedirs(lib_dir, exist_ok=True)
    os.makedirs(bin_dir, exist_ok=True)

    libcuda = os.path.join(lib_dir, f"libcuda.so.{driver_version}")
    libnvml = os.path.join(lib_dir, f"libnvidia-ml.so.{driver_version}")
    smi = os.path.join(bin_dir, "nvidia-smi")

    entries: list[tuple[str, int, bytes]] = [
        (libcuda, ELF_ET_DYN, b"mock-libcuda-e2e"),
        (libnvml, ELF_ET_DYN, b"mock-libnvml-e2e"),
        (smi, ELF_ET_EXEC, b"mock-nvidia-smi-e2e"),
    ]
    staged = {
        "multiarch": multiarch,
        "libcuda": libcuda,
        "libnvml": libnvml,
        "nvidia_smi": smi,
    }
    if include_checkpoint_helper:
        helper = os.path.join(bin_dir, "rvisor-gpu-checkpoint")
        entries.append((helper, ELF_ET_EXEC, b"mock-rvisor-gpu-checkpoint-e2e"))
        staged["checkpoint_helper"] = helper

    for path, e_type, tag in entries:
        with open(path, "wb") as fh:
            fh.write(_synthetic_elf64(e_type, e_machine, tag))
        os.chmod(path, 0o755)

    return staged


def _build_probe_guest_elf_x86_64(checks: list[tuple[bytes, int, bool, int]], ok_msg: bytes) -> bytes:
    """Build a tiny static x86_64 ELF64 that runs `openat(AT_FDCWD, path, flags, 0)` checks."""
    vaddr = 0x400000
    code_off = 64 + 56

    # Lay out strings at the end; patch RIP-relative displacements after assembling.
    code = bytearray()
    patch_sites: list[tuple[int, int]] = []  # (disp32_offset_in_code, string_index)
    strings: list[bytes] = []

    for path, open_flags, expect_ok, fail_code in checks:
        str_idx = len(strings)
        strings.append(path + b"\x00")
        # mov eax, 257 (SYS_openat)
        code += b"\xb8" + struct.pack("<I", 257)
        # mov rdi, -100 (AT_FDCWD, sign-extended to 64-bit)
        code += b"\x48\xc7\xc7" + struct.pack("<i", -100)
        # lea rsi, [rip + disp32]
        code += b"\x48\x8d\x35"
        patch_sites.append((len(code), str_idx))
        code += b"\x00\x00\x00\x00"
        # mov edx, open_flags
        code += b"\xba" + struct.pack("<I", open_flags)
        # xor r10d, r10d
        code += b"\x45\x31\xd2"
        # syscall
        code += b"\x0f\x05"
        # test rax, rax
        code += b"\x48\x85\xc0"
        if expect_ok:
            # jns +12 (skip fail block: mov eax,231 (5) + mov edi,fail (5) + syscall (2) = 12)
            code += b"\x79\x0c"
        else:
            # js +12 (expect negative errno)
            code += b"\x78\x0c"
        # fail block (12 bytes):
        code += b"\xb8" + struct.pack("<I", 231)  # SYS_exit_group
        code += b"\xbf" + struct.pack("<I", fail_code)
        code += b"\x0f\x05"
        if expect_ok:
            # close(rax): mov rdi, rax; mov eax, 3; syscall
            code += b"\x48\x89\xc7"
            code += b"\xb8" + struct.pack("<I", 3)
            code += b"\x0f\x05"

    # write(1, ok_msg, len(ok_msg))
    msg_idx = len(strings)
    strings.append(ok_msg)
    code += b"\xb8" + struct.pack("<I", 1)  # SYS_write
    code += b"\xbf" + struct.pack("<I", 1)  # stdout
    code += b"\x48\x8d\x35"
    patch_sites.append((len(code), msg_idx))
    code += b"\x00\x00\x00\x00"
    code += b"\xba" + struct.pack("<I", len(ok_msg))
    code += b"\x0f\x05"
    # exit_group(0)
    code += b"\xb8" + struct.pack("<I", 231)
    code += b"\x31\xff"
    code += b"\x0f\x05"

    # Append string table and patch RIP-relative displacements.
    str_offsets: list[int] = []
    for s in strings:
        str_offsets.append(len(code))
        code += s

    for disp_pos, str_idx in patch_sites:
        rip_after = disp_pos + 4
        disp = str_offsets[str_idx] - rip_after
        struct.pack_into("<i", code, disp_pos, disp)

    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_X86_64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + bytes(code)


def _build_probe_guest_elf_aarch64(checks: list[tuple[bytes, int, bool, int]], ok_msg: bytes) -> bytes:
    """Build a tiny static aarch64 ELF64 that runs `openat(AT_FDCWD, path, flags, 0)` checks."""
    vaddr = 0x400000
    code_off = 64 + 56

    insns: list[int] = []
    adr_sites: list[tuple[int, int]] = []  # (insn_index, string_index)
    strings: list[bytes] = []

    def movz(rd: int, imm16: int) -> int:
        return 0xD2800000 | ((imm16 & 0xFFFF) << 5) | rd

    def movn(rd: int, imm16: int) -> int:
        return 0x92800000 | ((imm16 & 0xFFFF) << 5) | rd

    def svc0() -> int:
        return 0xD4000001

    for path, open_flags, expect_ok, fail_code in checks:
        str_idx = len(strings)
        strings.append(path + b"\x00")
        insns.append(movz(8, 56))  # SYS_openat
        insns.append(movn(0, 99))  # AT_FDCWD = -100
        adr_sites.append((len(insns), str_idx))
        insns.append(0)  # placeholder for `adr x1, <str>`
        insns.append(movz(2, open_flags))
        insns.append(movz(3, 0))
        insns.append(svc0())
        if expect_ok:
            # tbz x0, #63, +4 (skip 3-insn fail block -> land at close)
            insns.append(0xB6F80000 | (4 << 5))
        else:
            # tbnz x0, #63, +4 (expect negative errno -> skip 3-insn fail block)
            insns.append(0xB7F80000 | (4 << 5))
        # fail block (3 insns):
        insns.append(movz(0, fail_code))
        insns.append(movz(8, 94))  # SYS_exit_group
        insns.append(svc0())
        if expect_ok:
            # close(x0)
            insns.append(movz(8, 57))  # SYS_close
            insns.append(svc0())

    # write(1, ok_msg, len(ok_msg))
    msg_idx = len(strings)
    strings.append(ok_msg)
    insns.append(movz(0, 1))
    adr_sites.append((len(insns), msg_idx))
    insns.append(0)  # placeholder for `adr x1, <ok_msg>`
    insns.append(movz(2, len(ok_msg)))
    insns.append(movz(8, 64))  # SYS_write
    insns.append(svc0())
    # exit_group(0)
    insns.append(movz(0, 0))
    insns.append(movz(8, 94))  # SYS_exit_group
    insns.append(svc0())

    code_bytes_len = len(insns) * 4
    str_offsets: list[int] = []
    str_blob = bytearray()
    for s in strings:
        str_offsets.append(code_bytes_len + len(str_blob))
        str_blob += s

    for insn_idx, str_idx in adr_sites:
        pc = insn_idx * 4
        imm = str_offsets[str_idx] - pc
        immlo = imm & 0x3
        immhi = (imm >> 2) & 0x7FFFF
        insns[insn_idx] = (immlo << 29) | (0x10 << 24) | (immhi << 5) | 1  # Rd = x1

    code = b"".join(struct.pack("<I", w) for w in insns) + bytes(str_blob)
    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_AARCH64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + code


def build_gpu_probe_guest_elf(expect_checkpoint_helper: bool = True) -> bytes:
    """Build a minimal static ELF64 guest for the current host arch that probes GPU nodes & driver layer."""
    arch, _, multiarch, _ = _host_arch_info()
    o_rdonly = 0
    o_rdwr = 2
    checks = [
        (b"/dev/nvidiactl", o_rdwr, True, 11),
        (b"/dev/nvidia0", o_rdwr, True, 12),
        (b"/dev/nvidia-uvm", o_rdwr, True, 13),
        (b"/dev/nvidia1", o_rdonly, False, 14),
        (b"/usr/bin/nvidia-smi", o_rdonly, True, 15),
        (f"/usr/lib/{multiarch}/libcuda.so.1".encode("ascii"), o_rdonly, True, 16),
        (b"/usr/bin/rvisor-gpu-checkpoint", o_rdonly, expect_checkpoint_helper, 17),
    ]
    ok_msg = b"gpu_e2e_ok\n"
    if arch == "x86_64":
        return _build_probe_guest_elf_x86_64(checks, ok_msg)
    return _build_probe_guest_elf_aarch64(checks, ok_msg)


def _build_hold_guest_elf_x86_64() -> bytes:
    """Build a tiny static x86_64 ELF64 that prints `held\\n` and sleeps in a `nanosleep` loop."""
    vaddr = 0x400000
    code_off = 64 + 56
    msg = b"held\n"

    code = bytearray()
    # write(1, msg, len(msg))
    code += b"\xb8" + struct.pack("<I", 1)  # SYS_write
    code += b"\xbf" + struct.pack("<I", 1)  # stdout
    code += b"\x48\x8d\x35"  # lea rsi, [rip + disp_msg]
    msg_disp_pos = len(code)
    code += b"\x00\x00\x00\x00"
    code += b"\xba" + struct.pack("<I", len(msg))
    code += b"\x0f\x05"

    # loop: nanosleep(&ts, NULL); jmp loop
    loop_off = len(code)
    code += b"\xb8" + struct.pack("<I", 35)  # SYS_nanosleep
    code += b"\x48\x8d\x3d"  # lea rdi, [rip + disp_ts]
    ts_disp_pos = len(code)
    code += b"\x00\x00\x00\x00"
    code += b"\x31\xf6"  # xor esi, esi
    code += b"\x0f\x05"  # syscall
    rel = loop_off - (len(code) + 2)
    code += b"\xeb" + struct.pack("<b", rel)

    # Align timespec to 8 bytes (code_off=120 is already 8-byte aligned).
    while len(code) % 8 != 0:
        code += b"\x90"
    ts_off = len(code)
    code += struct.pack("<qq", 1, 0)
    msg_off = len(code)
    code += msg

    struct.pack_into("<i", code, msg_disp_pos, msg_off - (msg_disp_pos + 4))
    struct.pack_into("<i", code, ts_disp_pos, ts_off - (ts_disp_pos + 4))

    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_X86_64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + bytes(code)


def _build_hold_guest_elf_aarch64() -> bytes:
    """Build a tiny static aarch64 ELF64 that prints `held\\n` and sleeps in a `nanosleep` loop."""
    vaddr = 0x400000
    code_off = 64 + 56
    msg = b"held\n"

    def movz(rd: int, imm16: int) -> int:
        return 0xD2800000 | ((imm16 & 0xFFFF) << 5) | rd

    def svc0() -> int:
        return 0xD4000001

    def adr(rd: int, pc_rel_bytes: int) -> int:
        immlo = pc_rel_bytes & 0x3
        immhi = (pc_rel_bytes >> 2) & 0x7FFFF
        return (immlo << 29) | (0x10 << 24) | (immhi << 5) | rd

    insns: list[int] = []
    # write(1, msg, len(msg))
    insns.append(movz(0, 1))
    msg_adr_idx = len(insns)
    insns.append(0)  # placeholder for `adr x1, msg`
    insns.append(movz(2, len(msg)))
    insns.append(movz(8, 64))  # SYS_write
    insns.append(svc0())

    # loop: nanosleep(&ts, NULL); b loop
    loop_idx = len(insns)
    ts_adr_idx = len(insns)
    insns.append(0)  # placeholder for `adr x0, ts`
    insns.append(movz(1, 0))
    insns.append(movz(8, 101))  # SYS_nanosleep
    insns.append(svc0())
    branch_off = (loop_idx - len(insns)) & 0x03FFFFFF
    insns.append(0x14000000 | branch_off)  # b loop

    if len(insns) % 2 != 0:
        insns.append(0xD503201F)  # nop (align timespec to 8 bytes)

    ts_off = len(insns) * 4
    msg_off = ts_off + 16
    insns[msg_adr_idx] = adr(1, msg_off - msg_adr_idx * 4)
    insns[ts_adr_idx] = adr(0, ts_off - ts_adr_idx * 4)

    code = b"".join(struct.pack("<I", w) for w in insns) + struct.pack("<qq", 1, 0) + msg
    total_size = code_off + len(code)
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\x00" * 9,
        ELF_ET_EXEC,
        ELF_EM_AARCH64,
        1,
        vaddr + code_off,
        64,
        0,
        0,
        64,
        56,
        1,
        0,
        0,
        0,
    )
    phdr = struct.pack("<IIQQQQQQ", 1, 5, 0, vaddr, vaddr, total_size, total_size, 0x1000)
    return ehdr + phdr + code


def build_gpu_hold_guest_elf() -> bytes:
    """Build a minimal static ELF64 guest for the current host arch that prints `held\\n` and sleeps."""
    arch, _, _, _ = _host_arch_info()
    if arch == "x86_64":
        return _build_hold_guest_elf_x86_64()
    return _build_hold_guest_elf_aarch64()


