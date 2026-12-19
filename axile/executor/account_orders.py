"""账户变化事件与终态持久化。"""

from __future__ import annotations

from enum import Enum, auto
from typing import Any

from loguru import logger

from axile.executor import order_recovery
from axile.server._native._trading import Order


class AccountEvent(Enum):
    """账户事实变化，与展示主题无关。"""

    QUOTE = auto()
    ORDER = auto()
    TRADE = auto()
    BALANCE = auto()
    SESSION = auto()
    FAILURE = auto()


class AccountRevisionChanged(RuntimeError):
    """查询期间账户已经更新，本次资金不能配给新持仓。"""


def _save_terminal(order: Order, context: dict[str, Any]) -> bool:
    execution_id = context.get("execution_id")
    account_id = context.get("account_id")
    algorithm = context.get("algorithm")
    if not execution_id or not algorithm or isinstance(account_id, bool) or not isinstance(account_id, (int, str)):
        return False
    try:
        return order_recovery.save_recovery(
            account_id=int(account_id),
            execution_id=str(execution_id),
            algorithm=str(algorithm),
            symbol=order.symbol,
            order_id=order.order_id,
            kind="terminal",
            details=order_recovery.order_terminal_details(order, position_side=context.get("position_side")),
        )
    except Exception:
        logger.exception("订单终态恢复记录写入失败 order_id={}", order.order_id)
        return False
