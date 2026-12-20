"""账户账本、回报接收与终态持久化。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from datetime import UTC, datetime
from enum import Enum, auto
from threading import RLock
from typing import Any
from uuid import uuid4

from loguru import logger

from axile.executor import order_recovery
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server._native._trading import AccountAssets, AccountLedger, Order, Trade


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

    __slots__ = ("on_change", "on_event", "on_disconnect", "control_lock", "control_signals")

    on_change: Callable[[bool], None] | None

    def __new__(cls):
        """按账户时钟初始化原生账本。"""
        return super().__new__(cls, clock_now_iso(tz=UTC))

    def __init__(self):
        self.control_lock = RLock()
        self.control_signals = {}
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

    @contextmanager
    def sending_order(self, symbol: str, reservation: int | None) -> Iterator[None]:
        """标记渠道发送窗口，退出时处理尚未归属的回报。"""
        execution = self.begin_send(symbol, reservation)
        try:
            yield
        finally:
            self.orders_changed(self.end_send(symbol, execution))

    def register_submission(self, symbol: str, order_id: str, context: dict[str, object]) -> None:
        """提交时冻结执行归属，补领早于登记到达的终态。"""
        if context.get("execution_id") and context.get("account_id") is not None and context.get("algorithm"):
            self.deliver_effects(self.register_terminal((symbol, order_id), dict(context)))

    def remember_assets(
        self,
        assets: AccountAssets,
        execution: str | None,
        *,
        revision: int | None = None,
        confirmed: list[Trade] | None = None,
        ctp: tuple | None = None,
        trading_day: str | None = None,
    ) -> AccountAssets:
        """将同一观测时点的资产、持仓和成交交给账本采纳。"""
        if not self.install_assets(
            assets,
            trading_day,
            (execution, revision),
            confirmed,
            ctp,
        ):
            raise AccountRevisionChanged("账户执行已开始或委托成交未对齐，无法采纳本次快照")
        self.changed(AccountEvent.ORDER if confirmed is not None else AccountEvent.BALANCE)
        return assets

    def apply_cash(
        self,
        revision: int,
        total: float,
        available: float,
        *,
        trading_day: str = "",
        commission: float | None = None,
        commission_currency: str | None = None,
        cash_balance: tuple[float | None, float | None] | None = None,
        raw: str = "",
    ) -> AccountAssets:
        """资金与对应的核对字段按同一账户版本更新。"""
        stamp = clock_now_iso(tz=UTC)
        update = (
            (stamp, datetime.fromisoformat(stamp).timestamp() * 1000),
            raw,
            trading_day,
            commission,
            commission_currency,
            cash_balance,
        )
        row = self.refresh_cash(revision, (total, available), update)
        if row is None:
            raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
        self.changed(AccountEvent.BALANCE)
        return row

    def accept_submission(self, symbol: str, token: int | None, order: Order) -> None:
        """将发送回执绑定到本轮预留。"""
        self.deliver_effects(self.submitted(symbol, token, order, clock_now_iso(tz=UTC)))

    def order_view(self) -> dict[str, Any]:
        """返回挂单、最近终态和同步进度。"""
        active, resolved, complete, error, version, sampled = self.order_snapshot()
        return {
            "data": active,
            "resolved": resolved,
            "complete": complete,
            "error": error,
            "version": version,
            "sampled_at": sampled,
        }

    def record_metadata(self, order_id: str, metadata: dict[str, Any]) -> Order | None:
        """按品种和委托号冻结执行归属，动态上下文不经过 JSON。"""
        context = deepcopy(metadata.get("execution_context") or {})
        symbol = str(metadata.get("symbol") or "")
        return self.remember_metadata(
            (symbol, order_id),
            (
                context.pop("execution_id", None),
                metadata.get("intent_id"),
                metadata.get("parent_order_id"),
                metadata.get("position_side"),
                (symbol, context),
            ),
        )

    def accept_confirmation(self, key, report, watermark, *, project):
        """接纳柜台查询结果，交付终态并返回成交补查要求。"""
        _, terminal, repair, effects = self.confirm_order(key, report, watermark, clock_now_iso(tz=UTC), project)
        self.deliver_effects(effects)
        return terminal, repair
