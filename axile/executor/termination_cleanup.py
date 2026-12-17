"""只允许当前执行、当前品种的有界终止清理，不解除新单门禁。"""

from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass

from axile.executor.algorithms.utils.clock import clock_monotonic


@dataclass(frozen=True)
class _CleanupScope:
    owner: object
    deadline: float


_scope: ContextVar[_CleanupScope | None] = ContextVar("termination_cleanup", default=None)


@contextmanager
def termination_cleanup_scope(owner: object, deadline: float) -> Iterator[None]:
    """向 SDK 传递 Rust 清理命令的绝对期限。"""
    token = _scope.set(_CleanupScope(owner, deadline))
    try:
        yield
    finally:
        _scope.reset(token)


def cleanup_query_allowed(owner: object) -> bool:
    """原生只读查询可继续，但仍受清理超时和渠道连接校验约束。"""
    scope = _scope.get()
    if scope is None or scope.owner is not owner:
        return False
    if clock_monotonic() >= scope.deadline:
        raise TimeoutError("终止清理超过时间预算")
    return True


def cleanup_timeout() -> float | None:
    """读取当前清理命令的剩余预算，渠道原生调用不得延长清理期。"""
    scope = _scope.get()
    if scope is None:
        return None
    left = scope.deadline - clock_monotonic()
    if left <= 0:
        raise TimeoutError("终止清理超过时间预算")
    return left
