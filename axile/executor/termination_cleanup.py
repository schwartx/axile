"""只允许当前执行、当前品种的有界终止清理，不解除新单门禁。"""

from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar

from axile.executor.algorithms.utils.clock import clock_monotonic

_scope: ContextVar[float | None] = ContextVar("termination_cleanup", default=None)


@contextmanager
def termination_cleanup_scope(deadline: float) -> Iterator[None]:
    """向 SDK 传递 Rust 清理命令的绝对期限。"""
    token = _scope.set(deadline)
    try:
        yield
    finally:
        _scope.reset(token)


def cleanup_timeout() -> float | None:
    """读取当前清理命令的剩余预算，渠道原生调用不得延长清理期。"""
    scope = _scope.get()
    if scope is None:
        return None
    left = scope - clock_monotonic()
    if left <= 0:
        raise TimeoutError("终止清理超过时间预算")
    return left
