#!/usr/bin/env python3
"""Derives a gVisor nvproxy allow-table TSV from a gVisor checkout.

Usage:
  python3 crates/rvisor-warden-gpu/tools/native_gpu_trace/extract_gvisor_nvproxy.py \
      --gvisor-dir /path/to/gvisor --driver 615.71.09 \
      -o crates/rvisor-warden-gpu/tools/native_gpu_trace/gvisor_nvproxy_615.71.09.tsv
"""

from __future__ import annotations

import argparse
import ast
import operator
import re
import subprocess
import sys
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


def strip_go_comments(src: str) -> str:
    src = re.sub(r"/\*.*?\*/", "", src, flags=re.S)
    return re.sub(r"//[^\n]*", "", src)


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


def parse_caps(expr: str) -> str:
    caps = set()
    for part in expr.split("|"):
        token = part.strip()
        if token.startswith("nvconf."):
            token = token[len("nvconf.") :]
        if token not in CAP_NAMES:
            raise ValueError(f"unknown capability token: {token!r} in {expr!r}")
        caps.update(CAP_NAMES[token])
    if "all" in caps:
        return "all"
    return "|".join(sorted(caps))


def clean_handler(expr: str) -> str:
    return expr.strip().replace("nvgpu.", "")


def split_top_level_comma(s: str) -> Tuple[str, str]:
    depth = 0
    for i, ch in enumerate(s):
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        elif ch == "," and depth == 0:
            return s[:i].strip(), s[i + 1 :].strip()
    raise ValueError(f"cannot split handler args: {s!r}")


def find_matching(text: str, start: int, open_ch: str, close_ch: str) -> int:
    depth = 0
    in_str = False
    esc = False
    for i in range(start, len(text)):
        ch = text[i]
        if in_str:
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return i
    raise ValueError(f"unmatched {open_ch!r} at offset {start}")


def parse_handler_call(call_expr: str) -> Tuple[str, str]:
    m = re.match(r"^(?:fe|ctrl|alloc|uvm)Handler\((.*)\)$", call_expr.strip(), re.S)
    if not m:
        raise ValueError(f"unexpected handler expression: {call_expr!r}")
    fn_expr, cap_expr = split_top_level_comma(m.group(1))
    return clean_handler(fn_expr), parse_caps(cap_expr)


def parse_abi_body(body: str) -> Tuple[Optional[str], Dict[str, Dict[str, Tuple[str, str]]], Dict[str, List[str]]]:
    """Parses a `func() *driverABI { ... }` body into (parent_var, updates, deletes)."""
    body = strip_go_comments(body)
    # Strip any `abi.getInfo = func() ...` closure so only the ABI maps remain.
    get_info = re.search(r"\babi\.getInfo\s*=\s*func\s*\(\)\s*\*DriverABIInfo\s*\{", body)
    if get_info:
        brace = body.index("{", get_info.start())
        end = find_matching(body, brace, "{", "}")
        body = body[: get_info.start()] + body[end + 1 :]

    updates: Dict[str, Dict[str, Tuple[str, str]]] = {f: {} for _, f in TABLE_FIELDS}
    deletes: Dict[str, List[str]] = {f: [] for _, f in TABLE_FIELDS}

    parent_m = re.search(r"\babi\s*:=\s*([A-Za-z0-9_]+)\(\)", body)
    if parent_m:
        parent = parent_m.group(1)
        for m in re.finditer(
            r"\babi\.(frontendIoctl|uvmIoctl|controlCmd|allocationClass)\[nvgpu\.([A-Za-z0-9_]+)\]\s*=\s*([^\n]+)",
            body,
        ):
            field, sym, rhs = m.group(1), m.group(2), m.group(3).strip()
            updates[field][sym] = parse_handler_call(rhs)
        for m in re.finditer(
            r"\bdelete\(\s*abi\.(frontendIoctl|uvmIoctl|controlCmd|allocationClass)\s*,\s*nvgpu\.([A-Za-z0-9_]+)\s*\)",
            body,
        ):
            deletes[m.group(1)].append(m.group(2))
        return parent, updates, deletes

    # Base constructor: `return &driverABI{ ... }`
    for _, field in TABLE_FIELDS:
        fm = re.search(rf"\b{field}\s*:\s*map\[[^\]]+\][A-Za-z0-9_]+\s*\{{", body)
        if not fm:
            continue
        brace = body.index("{", fm.start())
        end = find_matching(body, brace, "{", "}")
        map_body = body[brace + 1 : end]
        for line in map_body.splitlines():
            line = line.strip().rstrip(",")
            if not line:
                continue
            lm = re.match(r"^nvgpu\.([A-Za-z0-9_]+)\s*:\s*(.+)$", line)
            if lm:
                updates[field][lm.group(1)] = parse_handler_call(lm.group(2))
    return None, updates, deletes


def parse_version_go(version_go: Path) -> Tuple[Dict[str, Tuple], Dict[str, Tuple]]:
    """Returns (by_var, by_version) mapping to either ('alias', parent_var) or ('body', parent, updates, deletes)."""
    text = strip_go_comments(version_go.read_text())
    init_m = re.search(r"\babisOnce\.Do\(func\(\)\s*\{", text)
    if not init_m:
        raise ValueError("could not find abisOnce.Do in version.go")
    brace = text.index("{", init_m.start())
    end = find_matching(text, brace, "{", "}")
    init_body = text[brace + 1 : end]

    by_var: Dict[str, Tuple] = {}
    by_version: Dict[str, Tuple] = {}

    pos = 0
    stmt_re = re.compile(
        r"([A-Za-z0-9_]+)\s*(:?=)\s*(add(?:Unsupported)?DriverABI(?:WithChecksums)?\(|func\s*\(\)\s*\*driverABI\s*\{)"
    )
    while True:
        m = stmt_re.search(init_body, pos)
        if not m:
            break
        lhs = m.group(1)
        kind = m.group(3)
        if kind.startswith("func"):
            bstart = init_body.index("{", m.start(3))
            bend = find_matching(init_body, bstart, "{", "}")
            entry = ("body",) + parse_abi_body(init_body[bstart + 1 : bend])
            if lhs != "_":
                by_var[lhs] = entry
            pos = bend + 1
            continue

        pstart = init_body.index("(", m.start(3))
        pend = find_matching(init_body, pstart, "(", ")")
        call_args = init_body[pstart + 1 : pend]
        pos = pend + 1

        # Split top-level arguments of add*DriverABI(...)
        args: List[str] = []
        depth = 0
        in_str = False
        esc = False
        arg_start = 0
        for i, ch in enumerate(call_args):
            if in_str:
                if esc:
                    esc = False
                elif ch == "\\":
                    esc = True
                elif ch == '"':
                    in_str = False
                continue
            if ch == '"':
                in_str = True
            elif ch in "({[":
                depth += 1
            elif ch in ")}]":
                depth -= 1
            elif ch == "," and depth == 0:
                args.append(call_args[arg_start:i].strip())
                arg_start = i + 1
        args.append(call_args[arg_start:].strip())

        maj, minor, patch = int(args[0], 10), int(args[1], 10), int(args[2], 10)
        ver = f"{maj}.{minor:02d}.{patch:02d}"
        cons = args[-1]
        if cons.startswith("func"):
            bstart = cons.index("{")
            bend = find_matching(cons, bstart, "{", "}")
            entry = ("body",) + parse_abi_body(cons[bstart + 1 : bend])
        else:
            entry = ("alias", cons)

        by_version[ver] = entry
        if lhs != "_":
            by_var[lhs] = entry

    return by_var, by_version


def resolve_driver_abi(
    ver: str, by_var: Dict[str, Tuple], by_version: Dict[str, Tuple]
) -> Dict[str, Dict[str, Tuple[str, str]]]:
    if ver not in by_version:
        raise KeyError(f"driver version {ver} not found in version.go")

    def _eval(entry: Tuple) -> Dict[str, Dict[str, Tuple[str, str]]]:
        if entry[0] == "alias":
            return _eval(by_var[entry[1]])
        _, parent, updates, deletes = entry
        if parent is not None:
            abi = _eval(by_var[parent])
        else:
            abi = {f: {} for _, f in TABLE_FIELDS}
        for field, syms in deletes.items():
            for sym in syms:
                abi[field].pop(sym, None)
        for field, items in updates.items():
            abi[field].update(items)
        return abi

    return _eval(by_version[ver])


def parse_frontend_switches(
    frontend_go: Path, frontend_abi: Dict[str, Tuple[str, str]]
) -> Tuple[List[Tuple[str, str, str]], List[Tuple[str, str, str]]]:
    text = strip_go_comments(frontend_go.read_text())

    def extract_func(name: str) -> str:
        m = re.search(rf"\bfunc\s+{name}\s*\([^)]*\)[^{{]*\{{", text)
        if not m:
            raise ValueError(f"function {name} not found in frontend.go")
        bstart = text.index("{", m.start())
        bend = find_matching(text, bstart, "{", "}")
        return text[bstart + 1 : bend]

    # alloc_memory from rmAllocMemory
    am_handler, am_caps = frontend_abi["NV_ESC_RM_ALLOC_MEMORY"]
    am_body = extract_func("rmAllocMemory")
    alloc_mem: List[Tuple[str, str, str]] = []
    for m in re.finditer(r"\bcase\s+([^:]+):", am_body):
        for sym in re.findall(r"nvgpu\.([A-Za-z0-9_]+)", m.group(1)):
            alloc_mem.append((sym, am_handler, am_caps))

    # vid_heap from rmVidHeapControlCommon (or rmVidHeapControl if older)
    vh_handler, vh_caps = frontend_abi["NV_ESC_RM_VID_HEAP_CONTROL"]
    allow_os_desc = vh_handler == "rmVidHeapControlWithOSDescriptor"
    try:
        vh_body = extract_func("rmVidHeapControlCommon")
    except ValueError:
        vh_body = extract_func("rmVidHeapControl")

    sw_m = re.search(r"\bswitch\s+ioctlParams\.Function\s*\{", vh_body)
    if not sw_m:
        raise ValueError("switch ioctlParams.Function not found in frontend.go")
    sw_start = vh_body.index("{", sw_m.start())
    sw_end = find_matching(vh_body, sw_start, "{", "}")
    sw_body = vh_body[sw_start + 1 : sw_end]

    vid_heap: List[Tuple[str, str, str]] = []
    cases = list(re.finditer(r"\bcase\s+([^:]+):", sw_body))
    for i, cm in enumerate(cases):
        clause = sw_body[cm.end() : cases[i + 1].start() if i + 1 < len(cases) else len(sw_body)]
        if "if allowAllocOSDescriptor" in clause and not allow_os_desc:
            continue
        for sym in re.findall(r"nvgpu\.([A-Za-z0-9_]+)", cm.group(1)):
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


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--gvisor-dir", required=True, type=Path, help="Path to gVisor checkout")
    ap.add_argument("--driver", required=True, help="NVIDIA driver version (e.g. 615.71.09)")
    ap.add_argument("--commit", help="Override commit hash recorded in header")
    ap.add_argument("-o", "--output", type=Path, help="Output TSV file (default: stdout)")
    args = ap.parse_args()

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
