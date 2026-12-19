"""账户账本的渠道转换与执行唤醒。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from datetime import UTC, datetime
from enum import Enum, auto
from threading import Event, RLock
from typing import Any
from uuid import uuid4

from loguru import logger

from axile.executor import order_recovery
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.server._native._trading import AccountAssets, Order, Trade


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


class LedgerAdapter:
    """负责渠道调用和执行唤醒，交易事实由 AccountLedger 持有。"""

    def __init__(self, wake_execution: Callable[[], None] | None = None) -> None:
        from axile.server._native._trading import AccountLedger

        self.ledger = AccountLedger(clock_now_iso(tz=UTC))
        self.control_lock = RLock()
        self.control_signals: dict[int, Event] = {}
        self._wake_execution = wake_execution
        self.on_change: Callable[[], None] | None = None
        self.on_event: Callable[[AccountEvent], None] | None = None
        self.on_reconciled: Callable[[Order], None] | None = None
        self.on_order_snapshot: Callable[[list[Order]], None] | None = None

    def changed(self, source: AccountEvent) -> None:
        """只报告变化来源，交易执行的唤醒回调独立保留。"""
        if notify := self.on_event:
            notify(source)

    def record_failure(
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
        self.ledger.record_failure(
            (event_id or uuid4().hex, operation, outcome, symbol, order_id, message, clock_now_iso(tz=UTC))
        )

        self.changed(AccountEvent.FAILURE)

    @contextmanager
    def sending(self, symbol: str, reservation: int | None) -> Iterator[None]:
        """标记渠道发送窗口，退出时处理尚未归属的回报。"""
        execution = self.ledger.begin_send(symbol, reservation)
        try:
            yield
        finally:
            self.notify(self.ledger.end_send(symbol, execution))

    def notify(self, interrupted: bool) -> None:
        """账本判定中断时唤醒等待中的执行。"""
        self.changed(AccountEvent.ORDER)
        if interrupted and self._wake_execution:
            self._wake_execution()
        if (notify := self.on_change) is not None:
            notify()

    def register_terminal(self, symbol: str, order_id: str, context: dict[str, object]) -> None:
        """提交时冻结执行归属，补领早于登记到达的终态。"""
        if context.get("execution_id") and context.get("account_id") is not None and context.get("algorithm"):
            self.deliver(self.ledger.register_terminal((symbol, order_id), dict(context)))

    def deliver(self, effects: tuple[bool | None, list[tuple[Order, Any]] | None]) -> None:
        """只交付账本已领取的终态和已发生的状态变化。"""
        wake, tasks = effects
        for order, context in tasks or ():
            written = _save_terminal(order, context)
            self.ledger.finish_delivery(order, context, written)
        if wake is not None:
            self.notify(wake)

    def invalidate_assets(self) -> None:
        """撤销观测依据，同时唤醒依赖这份资产的读者。"""
        self.ledger.invalidate()
        self.changed(AccountEvent.BALANCE)

    def invalidate(self, message: str) -> None:
        """标记委托快照需要重新同步。"""
        self.ledger.invalidate_orders(message)
        self.changed(AccountEvent.SESSION)
        self.notify(False)

    def disconnect(self, message: str) -> None:
        """清除连接级数据，保留跨连接恢复约束。"""
        self.ledger.disconnect(message, clock_now_iso(tz=UTC))
        self.changed(AccountEvent.SESSION)
        with self.control_lock:
            for event in self.control_signals.values():
                event.set()
        self.notify(False)

    def trade(
        self,
        trade: Trade,
        unit: float | None,
        *,
        cash_stock: bool,
        require_close_split: bool,
        order: Order | None = None,
    ) -> bool:
        """提交单笔成交，仅首次交付时返回真。"""
        delivered, effects = self.ledger.record_trade(
            trade,
            (unit, cash_stock, require_close_split),
            (order, clock_now_iso(tz=UTC)) if order is not None else None,
        )
        self.deliver(effects)
        if delivered:
            self.changed(AccountEvent.TRADE)
        return delivered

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
        if not self.ledger.install_assets(
            assets,
            trading_day,
            (execution, revision),
            confirmed,
            ctp,
        ):
            raise AccountRevisionChanged("账户执行已开始或委托成交未对齐，无法采纳本次快照")
        self.changed(AccountEvent.BALANCE)
        return assets

    def refresh_cash(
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
        row = self.ledger.refresh_cash(revision, (total, available), update)
        if row is None:
            raise AccountRevisionChanged("资金查询期间委托或成交发生变化，请重新读取账户")
        self.changed(AccountEvent.BALANCE)
        return row

    def submitted(self, symbol: str, token: int | None, order: Order) -> None:
        """将发送回执绑定到本轮预留。"""
        self.deliver(self.ledger.submitted(symbol, token, order, clock_now_iso(tz=UTC)))

    def apply(
        self,
        order: Order,
        *,
        queried: bool = False,
        closing: bool | None = None,
        watermark: int | None = None,
    ) -> bool:
        """提交一条回报，返回账本是否采纳。"""
        accepted, effects = self.ledger.report(order, closing, queried, clock_now_iso(tz=UTC), watermark)
        self.deliver(effects)
        return accepted

    def confirm(
        self, key: tuple[str, str], report: Order | None, watermark: int, *, project: bool
    ) -> tuple[Order | None, bool]:
        """合并查询事实，调用方仅在对外查询或交付渠道回执时需要订单对象。"""
        accepted, terminal, repair, effects = self.ledger.confirm_order(
            key, report, watermark, clock_now_iso(tz=UTC), project or self.on_reconciled is not None
        )
        if accepted and report is not None and self.on_order_snapshot is not None:
            self.on_order_snapshot([report])
        self.deliver(effects)
        if terminal is not None and self.on_reconciled is not None:
            self.on_reconciled(terminal)
        return terminal, repair

    def replace(
        self,
        orders: list[Order],
        watermark: int,
        *,
        drop_missing: bool = False,
        symbol: str | None = None,
    ) -> list[int]:
        """按查询起始版本合并委托，交付已采纳行的下标。"""
        accepted, effects = self.ledger.reconcile_orders(orders, watermark, drop_missing, symbol, clock_now_iso(tz=UTC))
        if self.on_order_snapshot is not None:
            self.on_order_snapshot([orders[i] for i in accepted])
        self.deliver(effects)
        return accepted

    def snapshot(self) -> dict[str, Any]:
        """返回挂单、最近终态和同步进度。"""
        active, resolved, complete, error, version, sampled = self.ledger.order_snapshot()
        return {
            "data": active,
            "resolved": resolved,
            "complete": complete,
            "error": error,
            "version": version,
            "sampled_at": sampled,
        }

    def remember_metadata(self, order_id: str, metadata: dict[str, Any]) -> Order | None:
        """按品种和委托号冻结执行归属，动态上下文不经过 JSON。"""
        context = deepcopy(metadata.get("execution_context") or {})
        symbol = str(metadata.get("symbol") or "")
        return self.ledger.remember_metadata(
            (symbol, order_id),
            (
                context.pop("execution_id", None),
                metadata.get("intent_id"),
                metadata.get("parent_order_id"),
                metadata.get("position_side"),
                (symbol, context),
            ),
        )
