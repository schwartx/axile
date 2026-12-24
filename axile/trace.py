"""显式的结构化日志。开发环境直接调用，发布前可用 python -m axile.trace 预绑定。"""

from __future__ import annotations

import ast
import hashlib
import sys
from contextvars import ContextVar
from functools import lru_cache
from itertools import islice
from pathlib import Path
from types import CodeType

_leg = ContextVar("trace_leg", default=0)


def warmup() -> None:
    """为独立进程异步预热 Ring。账户进程自动执行，预热期间写入可能丢失。"""
    from axile.shared._native import _core

    _core.trace_warmup()


def stats() -> dict[str, int]:
    """当前进程累计的 Ring 领取、分配失败及丢失计数，独立于采集器和磁盘。"""
    from axile.shared._native import _core

    return _core.trace_stats()


def _site(line: int, column: int) -> int:
    if not 0 < line < 1 << 20 or not 0 <= column < 4096:
        raise ValueError("Trace source position out of range")
    return (line << 12) | column


def _build(source: bytes) -> int:
    return int.from_bytes(hashlib.sha256(source).digest()[:16], "big")


@lru_cache(maxsize=4096)
def _resolve(code: CodeType, offset: int):
    from axile.shared._native import _core

    # CPython 3.12+ uses two-byte code units. The column distinguishes same-line calls.
    line, _, column, _ = next(islice(code.co_positions(), offset // 2, None))
    if line is None or column is None:
        return None
    return _core.TraceSite(_build(Path(code.co_filename).read_bytes()), _site(line, column), _leg.get)


def trace(*values: object) -> None:
    """记录基础类型值。无源码或未开启位置表时应使用预绑定版本。"""
    frame = sys._getframe(1)
    try:
        target = _resolve(frame.f_code, frame.f_lasti)
    except (OSError, ValueError, StopIteration):
        return
    finally:
        del frame
    if target is not None:
        target(*values)


def prepare(source: Path, maps: Path, output: Path | None = None) -> None:
    """保存源码和映射，可选地为显式 trace 调用生成预绑定副本。"""
    raw = source.read_bytes()
    text = raw.decode("utf-8")
    tree = ast.parse(text, str(source))
    build = _build(raw)
    folder = maps / f"{build:032x}"
    folder.mkdir(parents=True, exist_ok=True)
    sites = sorted(
        (
            n
            for n in ast.walk(tree)
            if isinstance(n, ast.Call) and isinstance(n.func, ast.Name) and n.func.id == "trace"
        ),
        key=lambda n: (n.lineno, n.col_offset),
    )
    labels = []
    assignments = []
    lines = raw.splitlines(keepends=True)
    edits = []
    for node in sites:
        site = _site(node.lineno, node.col_offset)
        args = ", ".join(ast.unparse(arg) for arg in node.args)
        label = f"{source.name}:{node.lineno}:{node.col_offset} trace({args})"
        labels.append(f"{build:032x}/{site}\t{label}\n")
        if output is not None:
            name = f"_axsite_{site}"
            if name in text or node.keywords or any(isinstance(arg, ast.Starred) for arg in node.args):
                raise ValueError(f"Unsupported trace call at {label}")
            edits.append((node.func.lineno - 1, node.func.col_offset, name.encode()))
            assignments.append(f"{name} = _axtrace_native.TraceSite({build}, {site}, _axtrace_leg.get)")
    if output is not None:
        if output.resolve() == source.resolve():
            raise ValueError("Use a separate output file")
        imports = [
            n
            for n in tree.body
            if isinstance(n, ast.ImportFrom)
            and n.module == "axile.trace"
            and any(a.name == "trace" and not a.asname for a in n.names)
        ]
        if len(imports) != 1 or "_axtrace_native" in text or any(_shadow(n) for n in ast.walk(tree)):
            raise ValueError("Use one unshadowed module-level 'from axile.trace import trace'")
        for line, column, name in sorted(edits, reverse=True):
            original = lines[line]
            if original[column : column + 5] != b"trace":
                raise ValueError("Unrecognized trace name")
            lines[line] = original[:column] + name + original[column + 5 :]
        pos = imports[0].end_lineno
        block = [
            "from axile.shared._native import _core as _axtrace_native",
            "from axile.trace import _leg as _axtrace_leg",
            *assignments,
        ]
        lines.insert(pos, ("\n" + "\n".join(block) + "\n").encode())
        output.write_bytes(b"".join(lines))
    (folder / "source.py").write_bytes(raw)
    (folder / "map.tsv").write_text("".join(labels), encoding="utf-8")


def _shadow(node: ast.AST) -> bool:
    if isinstance(node, ast.Name):
        return node.id == "trace" and not isinstance(node.ctx, ast.Load)
    if isinstance(node, ast.arg):
        return node.arg == "trace"
    return isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)) and node.name == "trace"


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--maps", type=Path, required=True)
    parser.add_argument("--output", type=Path)
    options = parser.parse_args()
    prepare(options.source, options.maps, options.output)
