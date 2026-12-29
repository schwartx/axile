"""AXTRACE4 结构化埋点。常规站点只传业务标量。用户脚本回溯由 shared.python_exception 单独处理。"""

from __future__ import annotations

import hashlib
import sys
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from functools import lru_cache, wraps
from itertools import islice
from pathlib import Path
from types import CodeType
from typing import Any

_leg = ContextVar("trace_leg", default=0)
_operation: ContextVar[Callable[[], object | None] | None] = ContextVar("trace_operation", default=None)


def _local():
    get = _operation.get()
    return get() if get is not None else None


def capture():
    """只跨线程传递操作身份，不捕获 writer 或当前未提交的记录。"""
    try:
        from axile.shared._native import _core

        return _core.TraceOperation.capture() or _local()
    except (ImportError, AttributeError, RuntimeError):
        return _local()


def invoke(owner: Any, function: Callable, *args: Any, **kwargs: Any):
    """每个队列请求恢复自己的操作。业务函数只执行一次，异常照常传递。"""
    if owner is None:
        return function(*args, **kwargs)
    try:
        return owner.call(function, *args, **kwargs)
    finally:
        # An SDK Future may keep the exception and this frame indefinitely.
        del owner


@contextmanager
def starting(function: Callable[[], None]) -> Iterator[Callable[[], None]]:
    """只在等待 SDK 启动期间传递上下文，常驻线程不持有旧的连接操作。"""
    current = capture()

    def start() -> None:
        token = _operation.set(lambda: current)
        try:
            function()
        finally:
            _operation.reset(token)

    try:
        yield start
    finally:
        current = None


def report[**P, T](function: Callable[P, T]) -> Callable[P, T]:
    """同一行容纳 SDK 原始标量和入账判断，归属由账本确认。"""
    try:
        from axile.shared._native import _core

        run = _core.TraceOperation.report
    except (ImportError, AttributeError):
        return function

    @wraps(function)
    def callback(*args: P.args, **kwargs: P.kwargs) -> T:
        return run(function, *args, **kwargs)

    return callback


def child_identity() -> tuple[int, str] | None:
    """跨进程仅传明确的操作编号和归属。"""
    try:
        current = capture()
        return current.identity() if current is not None else None
    except (ImportError, AttributeError, ValueError, RuntimeError):
        return None


@contextmanager
def enter_child(identity: tuple[int, str] | None, *, probe: bool = False) -> Iterator[None]:
    """一次性子进程返回时归还上下文，不让进程退出丢掉结尾。"""
    owner = None
    if identity:
        try:
            from axile.shared._native import _core

            _core.trace_warmup(probe=probe)
            owner = _core.TraceOperation(*identity)
        except (ImportError, AttributeError, TypeError, ValueError, RuntimeError):
            pass
    token = _operation.set(lambda: owner)
    try:
        yield
    finally:
        owner = None
        _operation.reset(token)


def child_gap() -> bool:
    """子进程首条记录也可能未能领取 Ring。仅回传本次上下文的丢失事实。"""
    return getattr(_local(), "incomplete", True)


def inherit_gap() -> None:
    """标记父操作。既不等待子进程采集，也不借用其他请求的丢失计数。"""
    if mark := getattr(capture(), "mark_incomplete", None):
        mark()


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


def _source_build(path: Path, source: bytes) -> tuple[str, str]:
    """模块导入和离线工具共用同一指纹。正式安装只读构建标识。"""
    digest = hashlib.sha256(source)
    key = digest.hexdigest()[:32]
    if b"# @trace $" not in source or not any(line.lstrip().startswith(b"# @trace $") for line in source.splitlines()):
        return key, key
    rules = path.with_suffix(".trace.json")
    if rules.is_file():
        # A checkout hashes the one declared input, without loading any rules.
        digest.update(b"\0")
        digest.update(rules.read_bytes())
        return key, digest.hexdigest()[:32]
    stamp = Path(sys.prefix, "share", "axile", "builds", key)
    return key, stamp.read_text(encoding="ascii")


@lru_cache(maxsize=4096)
def _resolve(code: CodeType, offset: int, build: int):
    from axile.shared._native import _core

    # CPython 3.12+ uses two-byte code units. The column distinguishes same-line calls.
    line, _, column, _ = next(islice(code.co_positions(), offset // 2, None))
    if line is None or column is None:
        return None
    return _core.TraceSite(build, _site(line, column), _leg.get, _local)


@lru_cache(maxsize=1024)
def _module(filename: str) -> int:
    try:
        path = Path(filename)
        _, build = _source_build(path, path.read_bytes())
        return int(build, 16) if len(build) == 32 else 0
    except (OSError, ValueError):
        return 0


def _emit(code: CodeType, offset: int, build: int, values: tuple[object, ...]) -> None:
    if not build:
        return
    try:
        target = _resolve(code, offset, build)
        if target is not None:
            target(*values)
    except (ImportError, AttributeError, ValueError, StopIteration, RuntimeError, TypeError, OverflowError):
        # A disabled, incompatible or unavailable reader must not affect a trade.
        return


def bind(filename: str):
    """导入模块时固定源码版本。交易路径只查内存中的站点，不访问源码或映射。"""
    build = _module(filename)

    def trace(*values: object) -> None:
        frame = sys._getframe(1)
        _emit(frame.f_code, frame.f_lasti, build, values)

    return trace


def trace(*values: object) -> None:
    """供未预绑定的外部调用者使用。已接入的模块在导入时调用 bind。"""
    frame = sys._getframe(1)
    _emit(frame.f_code, frame.f_lasti, _module(frame.f_code.co_filename), values)
