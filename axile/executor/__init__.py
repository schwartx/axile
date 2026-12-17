"""统一执行接口与各交易渠道执行器。"""

from typing import TYPE_CHECKING, Any

from axile.executor.order_cancellation import CancelNotAllowedError

if TYPE_CHECKING:
    from axile.executor.abstract_executor import AbstractExecutor

__all__ = ["AbstractExecutor", "CancelNotAllowedError"]


def __getattr__(name: str) -> Any:
    """渠道声明会读取执行常量，按需加载反向依赖渠道注册表的执行器。"""
    if name == "AbstractExecutor":
        from axile.executor.abstract_executor import AbstractExecutor

        return AbstractExecutor
    raise AttributeError(name)
