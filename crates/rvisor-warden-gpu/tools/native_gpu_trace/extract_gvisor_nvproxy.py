#!/usr/bin/env python3
"""Derives a gVisor nvproxy allow-table TSV from a gVisor checkout.

Usage:
  python3 crates/rvisor-warden-gpu/tools/native_gpu_trace/extract_gvisor_nvproxy.py \
      --gvisor-dir /path/to/gvisor --driver 615.71.09 \
      -o crates/rvisor-warden-gpu/tools/native_gpu_trace/gvisor_nvproxy_615.71.09.tsv
  python3 crates/rvisor-warden-gpu/tools/native_gpu_trace/extract_gvisor_nvproxy.py --self-test
"""

from __future__ import annotations

import argparse
import ast
import operator
import re
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Dict, List, Optional, Tuple

CAP_NAMES = {
    "CapCompute": ["compute"],
    "CapDisplay": ["display"],
    "CapGraphics": ["graphics"],
    "CapNGX": ["ngx"],
    "CapUtility": ["utility"],
    "CapVideo": ["video"],
    "CapCompat32": ["compat32"],
    "CapFabricIMEXManagement": ["fabric-imex"],
    "CapProfiling": ["profiling"],
    "CapRDMA": ["rdma"],
    "ValidCapabilities": ["all"],
    "compUtil": ["compute", "utility"],
    "DefaultDriverCaps": ["compute", "utility"],
}

TABLE_FIELDS = [
    ("alloc", "allocationClass"),
    ("control", "controlCmd"),
    ("frontend", "frontendIoctl"),
    ("uvm", "uvmIoctl"),
]

FIELD_NAMES = {field for _, field in TABLE_FIELDS}

KNOWN_ABI_HELPERS = {
    "addDriverABI",
    "addUnsupportedDriverABI",
    "addDriverABIWithChecksums",
    "addUnsupportedDriverABIWithChecksums",
}

_BINOPS = {
    ast.Add: operator.add,
    ast.Sub: operator.sub,
    ast.Mult: operator.mul,
    ast.LShift: operator.lshift,
    ast.RShift: operator.rshift,
    ast.BitOr: operator.or_,
    ast.BitAnd: operator.and_,
}

_UNOPS = {
    ast.UAdd: operator.pos,
    ast.USub: operator.neg,
}

Op = Tuple[str, str, str, Optional[Tuple[str, str]]]


def line_no(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def parse_err(path: Path, text: str, offset: int, msg: str) -> ValueError:
    return ValueError(f"{path}:{line_no(text, offset)}: {msg}")


def snippet_at(text: str, offset: int) -> str:
    nl = text.find("\n", offset)
    end = len(text) if nl == -1 else nl
    return text[offset:end].strip()[:80]


def strip_go_comments(src: str) -> str:
    """Strips Go comments while preserving line numbers and string literals."""
    def _repl(m: re.Match[str]) -> str:
        s = m.group(0)
        if s[0] in ('"', "`", "'"):
            return s
        if s.startswith("/*"):
            return "\n" * s.count("\n")
        return ""

    return re.sub(
        r'"(?:\\.|[^"\\])*"|`[^`]*`|\'(?:\\.|[^\'\\])*\'|/\*.*?\*/|//[^\n]*',
        _repl,
        src,
        flags=re.S,
    )


def eval_int_expr(expr: str, env: Dict[str, int]) -> Optional[int]:
    expr = expr.strip()
    if not expr or "SizeBytes" in expr or "iota" in expr:
        return None
    expr = re.sub(r"\b(?:uint8|uint16|uint32|uint64|int|int32|int64|ClassID)\s*\(", "(", expr)
    expr = re.sub(r"'([^'\\])'", lambda m: str(ord(m.group(1))), expr)
    try:
        tree = ast.parse(expr, mode="eval")
    except SyntaxError:
        return None

    def _eval(node: ast.AST) -> int:
        if isinstance(node, ast.Expression):
            return _eval(node.body)
        if isinstance(node, ast.Constant) and isinstance(node.value, int):
            return node.value
        if isinstance(node, ast.Name):
            if node.id not in env:
                raise KeyError(node.id)
            return env[node.id]
        if isinstance(node, ast.BinOp) and type(node.op) in _BINOPS:
            return _BINOPS[type(node.op)](_eval(node.left), _eval(node.right))
        if isinstance(node, ast.UnaryOp) and type(node.op) in _UNOPS:
            return _UNOPS[type(node.op)](_eval(node.operand))
        raise ValueError("unsupported")

    try:
        return _eval(tree)
    except (KeyError, ValueError):
        return None


def parse_nvgpu_consts(nvgpu_dir: Path) -> Dict[str, int]:
    raw: Dict[str, str] = {}
    for path in sorted(nvgpu_dir.glob("*.go")):
        text = strip_go_comments(path.read_text())
        for m in re.finditer(r"^\s*const\s+([A-Za-z0-9_]+)\s*(?:[A-Za-z0-9_]+\s*)?=\s*(.+)$", text, re.M):
            raw[m.group(1)] = m.group(2).strip()
        for block in re.finditer(r"^\s*const\s*\((.*?)\n\s*\)", text, re.M | re.S):
            for line in block.group(1).splitlines():
                m = re.match(r"^\s*([A-Za-z0-9_]+)\s*(?:[A-Za-z0-9_]+\s*)?=\s*(.+)$", line)
                if m:
                    raw[m.group(1)] = m.group(2).strip()

    consts: Dict[str, int] = {}
    changed = True
    while changed:
        changed = False
        for name, expr in raw.items():
            if name in consts:
                continue
            val = eval_int_expr(expr, consts)
            if val is not None:
                consts[name] = val
                changed = True
    return consts


def parse_caps(expr: str, path: Path, text: str, offset: int) -> str:
    caps = set()
    for part in expr.split("|"):
        token = part.strip()
        if token.startswith("nvconf."):
            token = token[len("nvconf.") :]
        if token not in CAP_NAMES:
            raise parse_err(path, text, offset, f"unknown capability token {token!r} in {expr!r}")
        caps.update(CAP_NAMES[token])
    if "all" in caps:
        return "all"
    return "|".join(sorted(caps))


def clean_handler(expr: str) -> str:
    return expr.strip().replace("nvgpu.", "")


def split_top_level_comma(s: str, path: Path, text: str, offset: int) -> Tuple[str, str]:
    depth = 0
    for i, ch in enumerate(s):
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        elif ch == "," and depth == 0:
            return s[:i].strip(), s[i + 1 :].strip()
    raise parse_err(path, text, offset, f"cannot split handler args: {s!r}")


def find_matching(text: str, start: int, open_ch: str, close_ch: str, path: Path) -> int:
    depth = 0
    quote: Optional[str] = None
    esc = False
    for i in range(start, len(text)):
        ch = text[i]
        if quote is not None:
            if quote == "`":
                if ch == "`":
                    quote = None
                continue
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == quote:
                quote = None
            continue
        if ch in ('"', "`", "'"):
            quote = ch
        elif ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return i
    raise parse_err(path, text, start, f"unmatched {open_ch!r}")


def parse_handler_call(call_expr: str, path: Path, text: str, offset: int) -> Tuple[str, str]:
    m = re.match(r"^(?:fe|ctrl|alloc|uvm)Handler\((.*)\)$", call_expr.strip(), re.S)
    if not m:
        raise parse_err(path, text, offset, f"unexpected handler expression: {call_expr!r}")
    fn_expr, cap_expr = split_top_level_comma(m.group(1), path, text, offset)
    return clean_handler(fn_expr), parse_caps(cap_expr, path, text, offset)


def skip_ws(text: str, pos: int, end: int, extra: str = "") -> int:
    while pos < end and (text[pos].isspace() or text[pos] in extra):
        pos += 1
    return pos


def parse_abi_body(text: str, body_start: int, body_end: int, path: Path) -> Tuple[Optional[str], List[Op]]:
    """Parses a `func() *driverABI { ... }` body into (parent_var, ordered_ops)."""
    pos = skip_ws(text, body_start, body_end, ";")
    ops: List[Op] = []

    base_m = re.match(r"return\s+&driverABI\s*\{", text[pos:body_end])
    if base_m:
        brace = pos + base_m.end() - 1
        lit_end = find_matching(text, brace, "{", "}", path)
        if lit_end >= body_end:
            raise parse_err(path, text, pos, "driverABI literal extends past constructor body")
        trailing = skip_ws(text, lit_end + 1, body_end, ";")
        if trailing < body_end:
            raise parse_err(path, text, trailing, f"unexpected trailing code after return &driverABI: {snippet_at(text, trailing)!r}")

        fpos = skip_ws(text, brace + 1, lit_end, ",")
        while fpos < lit_end:
            fm = re.match(r"([A-Za-z0-9_]+)\s*:\s*", text[fpos:lit_end])
            if not fm:
                raise parse_err(path, text, fpos, f"unrecognized entry in &driverABI literal: {snippet_at(text, fpos)!r}")
            field = fm.group(1)
            vpos = fpos + fm.end()
            if field == "getInfo":
                gm = re.match(r"func\s*\(\)\s*\*DriverABIInfo\s*\{", text[vpos:lit_end])
                if not gm:
                    raise parse_err(path, text, vpos, f"unrecognized getInfo initializer: {snippet_at(text, vpos)!r}")
                gb = vpos + gm.end() - 1
                ge = find_matching(text, gb, "{", "}", path)
                fpos = skip_ws(text, ge + 1, lit_end, ",")
                continue
            if field not in FIELD_NAMES:
                raise parse_err(path, text, fpos, f"unrecognized driverABI field {field!r}")
            mm = re.match(r"map\[[^\]]+\][A-Za-z0-9_]+\s*\{", text[vpos:lit_end])
            if not mm:
                raise parse_err(path, text, vpos, f"expected map literal for {field}: {snippet_at(text, vpos)!r}")
            mb = vpos + mm.end() - 1
            me = find_matching(text, mb, "{", "}", path)
            cursor = mb + 1
            for raw_line in text[mb + 1 : me].splitlines(keepends=True):
                line_off = cursor
                cursor += len(raw_line)
                line = raw_line.strip().rstrip(",")
                if not line:
                    continue
                lm = re.match(r"^nvgpu\.([A-Za-z0-9_]+)\s*:\s*(.+)$", line)
                if not lm:
                    raise parse_err(path, text, line_off, f"unrecognized base map entry in {field}: {line!r}")
                ops.append(("set", field, lm.group(1), parse_handler_call(lm.group(2), path, text, line_off)))
            fpos = skip_ws(text, me + 1, lit_end, ",")
        return None, ops

    parent_m = re.match(r"abi\s*:=\s*([A-Za-z0-9_]+)\(\)", text[pos:body_end])
    if not parent_m:
        raise parse_err(path, text, pos, f"unrecognized ABI constructor start: {snippet_at(text, pos)!r}")
    parent = parent_m.group(1)
    pos += parent_m.end()
    saw_return = False

    while True:
        pos = skip_ws(text, pos, body_end, ";")
        if pos >= body_end:
            break

        ret_m = re.match(r"return\s+abi\b", text[pos:body_end])
        if ret_m:
            pos = skip_ws(text, pos + ret_m.end(), body_end, ";")
            if pos < body_end:
                raise parse_err(path, text, pos, f"unexpected code after return abi: {snippet_at(text, pos)!r}")
            saw_return = True
            break

        prev_gi = re.match(r"prevGetInfo\s*:=\s*abi\.getInfo\b", text[pos:body_end])
        if prev_gi:
            pos += prev_gi.end()
            continue

        gi_m = re.match(r"abi\.getInfo\s*=\s*func\s*\(\)\s*\*DriverABIInfo\s*\{", text[pos:body_end])
        if gi_m:
            gb = pos + gi_m.end() - 1
            ge = find_matching(text, gb, "{", "}", path)
            pos = ge + 1
            continue

        del_m = re.match(
            r"delete\(\s*abi\.([A-Za-z0-9_]+)\s*,\s*nvgpu\.([A-Za-z0-9_]+)\s*\)",
            text[pos:body_end],
        )
        if del_m:
            field, sym = del_m.group(1), del_m.group(2)
            if field not in FIELD_NAMES:
                raise parse_err(path, text, pos, f"unrecognized ABI map field {field!r} in delete")
            ops.append(("delete", field, sym, None))
            pos += del_m.end()
            continue

        set_m = re.match(
            r"abi\.([A-Za-z0-9_]+)\[nvgpu\.([A-Za-z0-9_]+)\]\s*=\s*",
            text[pos:body_end],
        )
        if set_m:
            field, sym = set_m.group(1), set_m.group(2)
            if field not in FIELD_NAMES:
                raise parse_err(path, text, pos, f"unrecognized ABI map field {field!r} in assignment")
            rhs_start = pos + set_m.end()
            hm = re.match(r"(?:fe|ctrl|alloc|uvm)Handler\(", text[rhs_start:body_end])
            if not hm:
                raise parse_err(path, text, rhs_start, f"unexpected handler call for {field}[{sym}]: {snippet_at(text, rhs_start)!r}")
            pstart = rhs_start + hm.end() - 1
            pend = find_matching(text, pstart, "(", ")", path)
            if pend >= body_end:
                raise parse_err(path, text, rhs_start, "handler call extends past constructor body")
            call_expr = text[rhs_start : pend + 1]
            ops.append(("set", field, sym, parse_handler_call(call_expr, path, text, rhs_start)))
            pos = pend + 1
            continue

        raise parse_err(path, text, pos, f"unrecognized statement in ABI constructor: {snippet_at(text, pos)!r}")

    if not saw_return:
        raise parse_err(path, text, body_start, "ABI constructor missing 'return abi'")
    return parent, ops


def split_top_level_args(text: str, start: int, end: int) -> List[Tuple[int, str]]:
    args: List[Tuple[int, str]] = []
    depth = 0
    quote: Optional[str] = None
    esc = False
    arg_start = start
    for i in range(start, end):
        ch = text[i]
        if quote is not None:
            if quote == "`":
                if ch == "`":
                    quote = None
                continue
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == quote:
                quote = None
            continue
        if ch in ('"', "`", "'"):
            quote = ch
        elif ch in "({[":
            depth += 1
        elif ch in ")}]":
            depth -= 1
        elif ch == "," and depth == 0:
            raw = text[arg_start:i]
            lead = len(raw) - len(raw.lstrip())
            args.append((arg_start + lead, raw.strip()))
            arg_start = i + 1
    raw = text[arg_start:end]
    lead = len(raw) - len(raw.lstrip())
    args.append((arg_start + lead, raw.strip()))
    return args


def parse_version_go(version_go: Path) -> Tuple[Dict[str, Tuple], Dict[str, Tuple]]:
    """Returns (by_var, by_version) mapping to either ('alias', parent_var) or ('body', parent, ops)."""
    text = strip_go_comments(version_go.read_text())
    init_m = re.search(r"\babisOnce\.Do\(func\(\)\s*\{", text)
    if not init_m:
        raise parse_err(version_go, text, 0, "could not find abisOnce.Do in version.go")
    brace = text.index("{", init_m.start())
    end = find_matching(text, brace, "{", "}", version_go)

    by_var: Dict[str, Tuple] = {}
    by_version: Dict[str, Tuple] = {}

    pos = brace + 1
    while True:
        pos = skip_ws(text, pos, end, ";")
        if pos >= end:
            break

        make_m = re.match(r"abis\s*=\s*make\(", text[pos:end])
        if make_m:
            pstart = pos + make_m.end() - 1
            pend = find_matching(text, pstart, "(", ")", version_go)
            pos = pend + 1
            continue

        fn_m = re.match(r"([A-Za-z0-9_]+)\s*(:?=)\s*func\s*\(\)\s*\*driverABI\s*\{", text[pos:end])
        if fn_m:
            lhs = fn_m.group(1)
            bstart = pos + fn_m.end() - 1
            bend = find_matching(text, bstart, "{", "}", version_go)
            entry = ("body",) + parse_abi_body(text, bstart + 1, bend, version_go)
            if lhs != "_":
                by_var[lhs] = entry
            pos = bend + 1
            continue

        call_m = re.match(r"(?:([A-Za-z0-9_]+)\s*(:?=)\s*)?([A-Za-z0-9_]+)\(", text[pos:end])
        if call_m:
            lhs = call_m.group(1)
            helper = call_m.group(3)
            if helper not in KNOWN_ABI_HELPERS:
                raise parse_err(version_go, text, pos, f"unknown ABI registration helper {helper!r}")
            pstart = pos + call_m.end() - 1
            pend = find_matching(text, pstart, "(", ")", version_go)
            args = split_top_level_args(text, pstart + 1, pend)
            if len(args) < 4:
                raise parse_err(version_go, text, pos, f"{helper} call has too few arguments ({len(args)})")
            try:
                maj, minor, patch = int(args[0][1], 10), int(args[1][1], 10), int(args[2][1], 10)
            except ValueError as exc:
                raise parse_err(version_go, text, pos, f"non-integer version in {helper}: {exc}") from exc
            ver = f"{maj}.{minor:02d}.{patch:02d}"
            cons_off, cons = args[-1]
            if cons.startswith("func"):
                fm = re.match(r"func\s*\(\)\s*\*driverABI\s*\{", cons)
                if not fm:
                    raise parse_err(version_go, text, cons_off, f"unexpected constructor signature: {snippet_at(text, cons_off)!r}")
                bstart = cons_off + fm.end() - 1
                bend = find_matching(text, bstart, "{", "}", version_go)
                entry = ("body",) + parse_abi_body(text, bstart + 1, bend, version_go)
            elif re.match(r"^[A-Za-z0-9_]+$", cons):
                entry = ("alias", cons)
            else:
                raise parse_err(version_go, text, cons_off, f"unrecognized constructor argument {cons!r}")

            by_version[ver] = entry
            if lhs and lhs != "_":
                by_var[lhs] = entry
            pos = pend + 1
            continue

        raise parse_err(version_go, text, pos, f"unrecognized statement in abisOnce.Do: {snippet_at(text, pos)!r}")

    return by_var, by_version


def resolve_driver_abi(
    ver: str, by_var: Dict[str, Tuple], by_version: Dict[str, Tuple]
) -> Dict[str, Dict[str, Tuple[str, str]]]:
    if ver not in by_version:
        raise KeyError(f"driver version {ver} not found in version.go")

    def _eval(entry: Tuple) -> Dict[str, Dict[str, Tuple[str, str]]]:
        if entry[0] == "alias":
            return _eval(by_var[entry[1]])
        _, parent, ops = entry
        if parent is not None:
            abi = _eval(by_var[parent])
        else:
            abi = {f: {} for _, f in TABLE_FIELDS}
        for op, field, sym, val in ops:
            if op == "delete":
                abi[field].pop(sym, None)
            else:
                assert val is not None
                abi[field][sym] = val
        return abi

    return _eval(by_version[ver])


def scan_switch_cases(
    text: str, sw_start: int, sw_end: int, path: Path
) -> List[Tuple[int, List[str], str]]:
    """Scans top-level `case` clauses of a switch body, tracking brace depth."""
    markers: List[Tuple[str, int, str, int]] = []
    depth = 0
    pdepth = 0
    quote: Optional[str] = None
    esc = False
    i = sw_start + 1
    while i < sw_end:
        ch = text[i]
        if quote is not None:
            if quote == "`":
                if ch == "`":
                    quote = None
                i += 1
                continue
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == quote:
                quote = None
            i += 1
            continue
        if ch in ('"', "`", "'"):
            quote = ch
            i += 1
            continue
        if ch == "{":
            depth += 1
            i += 1
            continue
        if ch == "}":
            depth -= 1
            i += 1
            continue
        if ch in "([":
            pdepth += 1
            i += 1
            continue
        if ch in ")]":
            pdepth -= 1
            i += 1
            continue
        if depth == 0 and pdepth == 0:
            prev_word = i > sw_start + 1 and (text[i - 1].isalnum() or text[i - 1] == "_")
            if not prev_word and text.startswith("case", i) and i + 4 < sw_end and not (text[i + 4].isalnum() or text[i + 4] == "_"):
                j = i + 4
                cp = 0
                cq: Optional[str] = None
                ce = False
                colon = -1
                while j < sw_end:
                    c2 = text[j]
                    if cq is not None:
                        if cq == "`":
                            if c2 == "`":
                                cq = None
                            j += 1
                            continue
                        if ce:
                            ce = False
                        elif c2 == "\\":
                            ce = True
                        elif c2 == cq:
                            cq = None
                        j += 1
                        continue
                    if c2 in ('"', "`", "'"):
                        cq = c2
                    elif c2 in "([{":
                        cp += 1
                    elif c2 in ")]}":
                        cp -= 1
                    elif c2 == ":" and cp == 0:
                        colon = j
                        break
                    j += 1
                if colon == -1:
                    raise parse_err(path, text, i, "unterminated case clause in switch")
                markers.append(("case", i, text[i + 4 : colon].strip(), colon + 1))
                i = colon + 1
                continue
            if not prev_word:
                dm = re.match(r"default\s*:", text[i:sw_end])
                if dm:
                    markers.append(("default", i, "", i + dm.end()))
                    i += dm.end()
                    continue
        i += 1

    out: List[Tuple[int, List[str], str]] = []
    for idx, (kind, pos, expr_str, body_start) in enumerate(markers):
        if kind != "case":
            continue
        clause_end = markers[idx + 1][1] if idx + 1 < len(markers) else sw_end
        clause = text[body_start:clause_end]
        items = [part.strip() for part in expr_str.split(",")]
        if not items or any(not item for item in items):
            raise parse_err(path, text, pos, f"cannot attribute empty switch case {expr_str!r}")
        syms: List[str] = []
        for item in items:
            sm = re.match(r"^nvgpu\.([A-Za-z0-9_]+)$", item)
            if not sm:
                raise parse_err(path, text, pos, f"cannot attribute switch case {item!r}")
            syms.append(sm.group(1))
        out.append((pos, syms, clause))
    return out


def parse_frontend_switches(
    frontend_go: Path, frontend_abi: Dict[str, Tuple[str, str]]
) -> Tuple[List[Tuple[str, str, str]], List[Tuple[str, str, str]]]:
    text = strip_go_comments(frontend_go.read_text())

    def extract_func_span(name: str) -> Tuple[int, int]:
        m = re.search(rf"\bfunc\s+{name}\s*\([^)]*\)[^{{]*\{{", text)
        if not m:
            raise parse_err(frontend_go, text, 0, f"function {name} not found in frontend.go")
        bstart = text.index("{", m.start())
        bend = find_matching(text, bstart, "{", "}", frontend_go)
        return bstart + 1, bend

    def find_switch(fn_start: int, fn_end: int, expr_pat: str, desc: str) -> Tuple[int, int]:
        sw_m = re.search(rf"\bswitch\s+{expr_pat}\s*\{{", text[fn_start:fn_end])
        if not sw_m:
            raise parse_err(frontend_go, text, fn_start, f"switch {desc} not found in frontend.go")
        sw_start = fn_start + sw_m.end() - 1
        sw_end = find_matching(text, sw_start, "{", "}", frontend_go)
        return sw_start, sw_end

    # alloc_memory from rmAllocMemory
    am_handler, am_caps = frontend_abi["NV_ESC_RM_ALLOC_MEMORY"]
    am_start, am_end = extract_func_span("rmAllocMemory")
    sw_start, sw_end = find_switch(am_start, am_end, r"ioctlParams\.Params\.HClass", "ioctlParams.Params.HClass")
    alloc_mem: List[Tuple[str, str, str]] = []
    for _, syms, _ in scan_switch_cases(text, sw_start, sw_end, frontend_go):
        for sym in syms:
            alloc_mem.append((sym, am_handler, am_caps))

    # vid_heap from rmVidHeapControlCommon (or rmVidHeapControl if older)
    vh_handler, vh_caps = frontend_abi["NV_ESC_RM_VID_HEAP_CONTROL"]
    allow_os_desc = vh_handler == "rmVidHeapControlWithOSDescriptor"
    try:
        vh_start, vh_end = extract_func_span("rmVidHeapControlCommon")
    except ValueError:
        vh_start, vh_end = extract_func_span("rmVidHeapControl")

    sw_start, sw_end = find_switch(vh_start, vh_end, r"ioctlParams\.Function", "ioctlParams.Function")
    vid_heap: List[Tuple[str, str, str]] = []
    for _, syms, clause in scan_switch_cases(text, sw_start, sw_end, frontend_go):
        if "if allowAllocOSDescriptor" in clause and not allow_os_desc:
            continue
        for sym in syms:
            vid_heap.append((sym, vh_handler, vh_caps))

    return alloc_mem, vid_heap


def git_short_commit(gvisor_dir: Path) -> str:
    res = subprocess.run(
        ["git", "-C", str(gvisor_dir), "rev-parse", "--short=12", "HEAD"],
        capture_output=True,
        text=True,
    )
    if res.returncode == 0 and res.stdout.strip():
        return res.stdout.strip()
    return "unknown"


def run_self_test() -> int:
    def expect_fail(fn, want_file: str, want_line: int, desc: str) -> None:
        try:
            fn()
        except ValueError as exc:
            msg = str(exc)
            want = f"{want_file}:{want_line}:"
            if want not in msg:
                raise AssertionError(f"{desc}: expected {want!r} in error {msg!r}")
            return
        raise AssertionError(f"{desc}: expected ValueError, succeeded instead")

    with tempfile.TemporaryDirectory(prefix="gvisor-nvproxy-selftest-") as td:
        root = Path(td)
        nvgpu = root / "pkg" / "abi" / "nvgpu"
        nvproxy = root / "pkg" / "sentry" / "devices" / "nvproxy"
        nvgpu.mkdir(parents=True)
        nvproxy.mkdir(parents=True)

        (nvgpu / "consts.go").write_text(
            "package nvgpu\n"
            "const (\n"
            "\tNV_ESC_RM_ALLOC_MEMORY = 0x27\n"
            "\tNV_ESC_RM_VID_HEAP_CONTROL = 0x4a\n"
            "\tNV_ESC_RM_FREE = 0x29\n"
            "\tCMD_A = 0x1001\n"
            "\tCMD_B = 0x1002\n"
            "\tCLASS_X = 0x0041\n"
            "\tNV01_MEMORY_SYSTEM = 0x003e\n"
            "\tNVOS32_FUNCTION_ALLOC_SIZE = 2\n"
            "\tNVOS32_FUNCTION_ALLOC_OS_DESCRIPTOR = 27\n"
            ")\n"
        )

        # 1. Valid Go snippet: statement order (delete then set; set then delete), nested switch, default.
        ver_ok = nvproxy / "version.go"
        ver_ok.write_text(
            "package nvproxy\n"
            "func init() {\n"
            "\tabisOnce.Do(func() {\n"
            "\t\tabis = make(map[nvconf.DriverVersion]driverABIEntry)\n"
            "\t\tv535 := addUnsupportedDriverABI(535, 1, 0, func() *driverABI {\n"
            "\t\t\treturn &driverABI{\n"
            "\t\t\t\tfrontendIoctl: map[uint32]frontendIoctlHandler{\n"
            "\t\t\t\t\tnvgpu.NV_ESC_RM_ALLOC_MEMORY: feHandler(rmAllocMemory, compUtil),\n"
            "\t\t\t\t\tnvgpu.NV_ESC_RM_VID_HEAP_CONTROL: feHandler(rmVidHeapControl, compUtil),\n"
            "\t\t\t\t\tnvgpu.NV_ESC_RM_FREE: feHandler(rmFree, compUtil),\n"
            "\t\t\t\t},\n"
            "\t\t\t\tcontrolCmd: map[uint32]controlCmdHandler{\n"
            "\t\t\t\t\tnvgpu.CMD_A: ctrlHandler(rmControlSimple, compUtil),\n"
            "\t\t\t\t},\n"
            "\t\t\t\tallocationClass: map[uint32]allocationClassHandler{\n"
            "\t\t\t\t\tnvgpu.CLASS_X: allocHandler(rmAllocSimple, nvconf.CapGraphics),\n"
            "\t\t\t\t},\n"
            "\t\t\t\tuvmIoctl: map[uint32]uvmIoctlHandler{},\n"
            "\t\t\t\tgetInfo: func() *DriverABIInfo {\n"
            "\t\t\t\t\treturn nil\n"
            "\t\t\t\t},\n"
            "\t\t\t}\n"
            "\t\t})\n"
            "\t\thelper := func() *driverABI {\n"
            "\t\t\tabi := v535()\n"
            "\t\t\t// Delete then re-add CMD_A; add then delete CMD_B.\n"
            "\t\t\tdelete(abi.controlCmd, nvgpu.CMD_A)\n"
            "\t\t\tabi.controlCmd[nvgpu.CMD_A] = ctrlHandler(rmControlV2, nvconf.CapGraphics|nvconf.CapFabricIMEXManagement)\n"
            "\t\t\tabi.controlCmd[nvgpu.CMD_B] = ctrlHandler(rmControlSimple, compUtil)\n"
            "\t\t\tdelete(abi.controlCmd, nvgpu.CMD_B)\n"
            "\t\t\tabi.frontendIoctl[nvgpu.NV_ESC_RM_VID_HEAP_CONTROL] = feHandler(rmVidHeapControlWithOSDescriptor, compUtil)\n"
            "\t\t\tprevGetInfo := abi.getInfo\n"
            "\t\t\tabi.getInfo = func() *DriverABIInfo { return prevGetInfo() }\n"
            "\t\t\treturn abi\n"
            "\t\t}\n"
            "\t\t_ = addDriverABI(580, 2, 3, \"a\", \"b\", helper)\n"
            "\t})\n"
            "}\n"
        )
        fe_ok = nvproxy / "frontend.go"
        fe_ok.write_text(
            "package nvproxy\n"
            "func rmAllocMemory(fi *frontendIoctlState) (uintptr, error) {\n"
            "\tswitch ioctlParams.Params.HClass {\n"
            "\tcase nvgpu.NV01_MEMORY_SYSTEM:\n"
            "\t\tswitch inner {\n"
            "\t\tcase 999:\n"
            "\t\t\treturn 0, nil\n"
            "\t\t}\n"
            "\t\treturn rmAllocMemorySystem(fi)\n"
            "\tdefault:\n"
            "\t\treturn 0, linuxerr.EINVAL\n"
            "\t}\n"
            "}\n"
            "func rmVidHeapControlCommon(fi *frontendIoctlState, allowAllocOSDescriptor bool) (uintptr, error) {\n"
            "\tswitch ioctlParams.Function {\n"
            "\tcase nvgpu.NVOS32_FUNCTION_ALLOC_SIZE:\n"
            "\t\treturn rmVidHeapControlAllocSize(fi)\n"
            "\tcase nvgpu.NVOS32_FUNCTION_ALLOC_OS_DESCRIPTOR:\n"
            "\t\tif allowAllocOSDescriptor {\n"
            "\t\t\treturn rmVidHeapControlAllocOSDescriptor(fi)\n"
            "\t\t}\n"
            "\tdefault:\n"
            "\t\t// if allowAllocOSDescriptor inside default must not affect previous case\n"
            "\t\treturn 0, linuxerr.EINVAL\n"
            "\t}\n"
            "}\n"
        )

        consts = parse_nvgpu_consts(nvgpu)
        by_var, by_ver = parse_version_go(ver_ok)
        abi535 = resolve_driver_abi("535.01.00", by_var, by_ver)
        abi580 = resolve_driver_abi("580.02.03", by_var, by_ver)
        assert abi580["controlCmd"] == {"CMD_A": ("rmControlV2", "fabric-imex|graphics")}, abi580["controlCmd"]
        am535, vh535 = parse_frontend_switches(fe_ok, abi535["frontendIoctl"])
        am580, vh580 = parse_frontend_switches(fe_ok, abi580["frontendIoctl"])
        assert [s for s, _, _ in am535] == ["NV01_MEMORY_SYSTEM"]
        assert [s for s, _, _ in vh535] == ["NVOS32_FUNCTION_ALLOC_SIZE"]
        assert [s for s, _, _ in vh580] == ["NVOS32_FUNCTION_ALLOC_SIZE", "NVOS32_FUNCTION_ALLOC_OS_DESCRIPTOR"]
        assert consts["CMD_A"] == 0x1001

        # 2. Unrecognized statement in derived ABI constructor body (line 8).
        bad_body = nvproxy / "bad_body.go"
        bad_body.write_text(
            "package nvproxy\n"
            "func init() {\n"
            "\tabisOnce.Do(func() {\n"
            "\t\tv535 := addUnsupportedDriverABI(535, 1, 0, func() *driverABI {\n"
            "\t\t\treturn &driverABI{}\n"
            "\t\t})\n"
            "\t\t_ = addUnsupportedDriverABI(580, 1, 0, func() *driverABI {\n"
            "\t\t\tabi := v535()\n"
            "\t\t\tregisterExtra(abi)\n"
            "\t\t\treturn abi\n"
            "\t\t})\n"
            "\t})\n"
            "}\n"
        )
        expect_fail(lambda: parse_version_go(bad_body), "bad_body.go", 9, "unrecognized constructor statement")

        # 3. Unrecognized entry in base map literal (line 7).
        bad_map = nvproxy / "bad_map.go"
        bad_map.write_text(
            "package nvproxy\n"
            "func init() {\n"
            "\tabisOnce.Do(func() {\n"
            "\t\t_ = addUnsupportedDriverABI(535, 1, 0, func() *driverABI {\n"
            "\t\t\treturn &driverABI{\n"
            "\t\t\t\tcontrolCmd: map[uint32]controlCmdHandler{\n"
            "\t\t\t\t\tlocalKey: ctrlHandler(rmControlSimple, compUtil),\n"
            "\t\t\t\t},\n"
            "\t\t\t}\n"
            "\t\t})\n"
            "\t})\n"
            "}\n"
        )
        expect_fail(lambda: parse_version_go(bad_map), "bad_map.go", 7, "unrecognized base map entry")

        # 4. Unknown registration helper in abisOnce.Do (line 4).
        bad_helper = nvproxy / "bad_helper.go"
        bad_helper.write_text(
            "package nvproxy\n"
            "func init() {\n"
            "\tabisOnce.Do(func() {\n"
            "\t\t_ = addCustomDriverABI(580, 1, 0, func() *driverABI { return &driverABI{} })\n"
            "\t})\n"
            "}\n"
        )
        expect_fail(lambda: parse_version_go(bad_helper), "bad_helper.go", 4, "unknown ABI helper")

        # 5. Unattributable case in frontend.go switch (line 4).
        bad_fe = nvproxy / "bad_frontend.go"
        bad_fe.write_text(
            "package nvproxy\n"
            "func rmAllocMemory(fi *frontendIoctlState) (uintptr, error) {\n"
            "\tswitch ioctlParams.Params.HClass {\n"
            "\tcase 0x42:\n"
            "\t\treturn 0, nil\n"
            "\t}\n"
            "}\n"
        )
        expect_fail(
            lambda: parse_frontend_switches(bad_fe, abi535["frontendIoctl"]),
            "bad_frontend.go",
            4,
            "unattributable switch case",
        )

    print("extract_gvisor_nvproxy.py --self-test: PASS")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--self-test", action="store_true", help="Run synthetic parser self-tests and exit")
    ap.add_argument("--gvisor-dir", type=Path, help="Path to gVisor checkout")
    ap.add_argument("--driver", help="NVIDIA driver version (e.g. 615.71.09)")
    ap.add_argument("--commit", help="Override commit hash recorded in header")
    ap.add_argument("-o", "--output", type=Path, help="Output TSV file (default: stdout)")
    args = ap.parse_args()

    if args.self_test:
        return run_self_test()
    if not args.gvisor_dir or not args.driver:
        ap.error("--gvisor-dir and --driver are required unless --self-test is given")

    nvgpu_dir = args.gvisor_dir / "pkg" / "abi" / "nvgpu"
    nvproxy_dir = args.gvisor_dir / "pkg" / "sentry" / "devices" / "nvproxy"
    consts = parse_nvgpu_consts(nvgpu_dir)
    by_var, by_version = parse_version_go(nvproxy_dir / "version.go")
    abi = resolve_driver_abi(args.driver, by_var, by_version)
    alloc_mem, vid_heap = parse_frontend_switches(nvproxy_dir / "frontend.go", abi["frontendIoctl"])
    commit = args.commit or git_short_commit(args.gvisor_dir)

    lines = [
        f"# gVisor nvproxy allow tables for NVIDIA driver {args.driver}: pkg/sentry/devices/nvproxy/version.go",
        f"# (allocationClass, controlCmd, frontendIoctl, uvmIoctl of the {args.driver} driverABI with its",
        "# inherited entries) and frontend.go (rmAllocMemory classes, rmVidHeapControl functions) at gVisor",
        f"# commit {commit}. Columns: table, value, symbol, handler, capabilities.",
    ]

    for table, field in TABLE_FIELDS:
        rows = []
        for sym, (handler, caps) in abi[field].items():
            if sym not in consts:
                raise KeyError(f"constant {sym} not found in pkg/abi/nvgpu")
            val_hex = f"0x{consts[sym]:x}"
            rows.append((val_hex, sym, handler, caps))
        rows.sort(key=lambda r: (r[0], r[1]))
        for val_hex, sym, handler, caps in rows:
            lines.append(f"{table}\t{val_hex}\t{sym}\t{handler}\t{caps}")

    for table, items in [("alloc_memory", alloc_mem), ("vid_heap", vid_heap)]:
        rows = []
        for sym, handler, caps in items:
            if sym not in consts:
                raise KeyError(f"constant {sym} not found in pkg/abi/nvgpu")
            val_hex = f"0x{consts[sym]:x}"
            rows.append((val_hex, sym, handler, caps))
        rows.sort(key=lambda r: (r[0], r[1]))
        for val_hex, sym, handler, caps in rows:
            lines.append(f"{table}\t{val_hex}\t{sym}\t{handler}\t{caps}")

    out = "\n".join(lines) + "\n"
    if args.output:
        args.output.write_text(out)
    else:
        sys.stdout.write(out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
