"""账户账本、回报接收与终态持久化。"""

from __future__ import annotations

from collections.abc import Callable
from datetime import UTC
from enum import Enum, auto
from typing import Any
from uuid import uuid4

from loguru import logger

from axile.executor import order_recovery
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server._native._trading import AccountLedger, Order, Trade


class AccountEvent(Enum):
    """账户事实变化，与展示主题无关。"""

    QUOTE = auto()
    ORDER = auto()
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


class Ledger(AccountLedger):
    """每个账户连接共用一个原生账本。在写入结束后分别通知账户和执行端。"""

    __slots__ = ("on_change", "on_event", "on_disconnect")

    on_change: Callable[[bool], None] | None

    def __new__(cls):
        """按账户时钟初始化原生账本。"""
        return super().__new__(cls, clock_now_iso(tz=UTC))

    def __init__(self):
        self.on_change = None
        self.on_event: Callable[[AccountEvent], None] | None = None
        self.on_disconnect: Callable[[str], None] | None = None

    def changed(self, source: AccountEvent) -> None:
        """通知账户运行时更新对应主题。"""
        if notify := self.on_event:
            notify(source)

    def orders_changed(self, interrupted: bool) -> None:
        """订单变化同时唤醒执行等待。"""
        self.changed(AccountEvent.ORDER)
        if wake := self.on_change:
            wake(interrupted)

    def invalidate_assets(self) -> None:
        """撤销资产依据。"""
        self.invalidate()
        self.changed(AccountEvent.BALANCE)

    def orders_uncertain(self, message: str) -> None:
        """委托需要重新核对。"""
        self.invalidate_orders(message)
        self.changed(AccountEvent.SESSION)
        self.orders_changed(False)

    def disconnected(self, reason: str) -> None:
        """清除连接级数据并保留恢复约束。"""
        if interrupt := self.on_disconnect:
            interrupt(reason)
        self.disconnect(reason, clock_now_iso(tz=UTC))
        self.changed(AccountEvent.SESSION)
        self.orders_changed(False)

    def report_failure(
        self,
        operation: str,
        symbol: str,
        order_id: str | None,
        message: str,
        *,
        event_id: str | None = None,
        outcome: str = "unknown",
    ) -> None:
        """保存渠道操作失败的审计信息。"""
        self.record_failure(
            (event_id or uuid4().hex, operation, outcome, symbol, order_id, message, clock_now_iso(tz=UTC))
        )

        self.changed(AccountEvent.FAILURE)

    def accept_orders(
        self,
        orders: list[Order],
        watermark: int,
        *,
        drop_missing: bool = False,
        symbol: str | None = None,
    ) -> list[int]:
        """按查询起始版本合并委托，交付已采纳行的下标。"""
        accepted, effects = self.reconcile_orders(orders, watermark, drop_missing, symbol, clock_now_iso(tz=UTC))
        self.deliver_effects(effects)
        return accepted

    def accept_order(
        self,
        order: Order,
        *,
        queried: bool = False,
        closing: bool | None = None,
        watermark: int | None = None,
    ) -> bool:
        """提交一条回报，返回账本是否采纳。"""
        accepted, effects = self.report(order, closing, queried, clock_now_iso(tz=UTC), watermark)
        self.deliver_effects(effects)
        return accepted

    def apply_trade(
        self,
        trade: Trade,
        unit: float | None,
        *,
        cash_stock: bool,
        require_close_split: bool,
        order: Order | None = None,
    ) -> bool:
        """提交单笔成交，仅首次交付时返回真。"""
        delivered, effects = self.record_trade(
            trade,
            (unit, cash_stock, require_close_split),
            (order, clock_now_iso(tz=UTC)) if order is not None else None,
        )
        self.deliver_effects(effects)
        return delivered

    def deliver_effects(self, effects: tuple[bool | None, list[tuple[Order, Any]] | None]) -> None:
        """只交付账本已领取的终态和已发生的状态变化。"""
        wake, tasks = effects
        for order, context in tasks or ():
            written = _save_terminal(order, context)
            self.finish_delivery(order, context, written)
        if wake is not None:
            self.orders_changed(wake)
