"""统一交易编排与 SDK 会话契约。"""

from typing import TYPE_CHECKING, Any

from axile.executor.broker import Broker
from axile.executor.order_cancellation import CancelNotAllowedError

if TYPE_CHECKING:
    from axile.executor.core import TradingAccount
    from axile.executor.execution_pump import Executor

__all__ = ["Broker", "Executor", "TradingAccount", "CancelNotAllowedError"]


def __getattr__(name: str) -> Any:
    """渠道声明会读取执行常量，按需加载反向依赖渠道注册表的执行器。"""
    if name == "Executor":
        from axile.executor.execution_pump import Executor

        return Executor
    if name == "TradingAccount":
        from axile.executor.core import TradingAccount

        return TradingAccount
    raise AttributeError(name)
