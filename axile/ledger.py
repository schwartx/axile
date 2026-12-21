"""账户账本、标准回报与状态变更。"""

from __future__ import annotations

from collections.abc import Callable, Iterator
from contextlib import contextmanager
from copy import deepcopy
from datetime import UTC
from enum import Enum, auto
from typing import Any
from uuid import uuid4

from axile.executor.algorithms.utils.clock import clock_now, clock_now_iso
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


class Ledger(AccountLedger):
    """每个账户进程持有一个原生账本。在写入结束后分别通知账户和执行端。"""

    __slots__ = ("cancel_requests", "on_change", "on_event", "on_disconnect")

    on_change: Callable[[bool], None] | None

    def __new__(cls):
        """按账户时钟初始化原生账本。"""
        return super().__new__(cls, clock_now_iso(tz=UTC))

    def __init__(self):
        self.cancel_requests: dict[tuple[str, str], object] = {}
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

    def trading_day(self, day: str) -> bool:
        """首个交易日只登记日期，跨日才撤销旧会话许可并唤醒等待者。"""
        if not super().trading_day(day):
            return False
        self._session_invalidated("交易日切换，等待账户同步")
        return True

    def disconnected(self, reason: str) -> None:
        """中止当前执行，保留当日委托与成交。"""
        self.disconnect(reason, clock_now_iso(tz=UTC))
        self._session_invalidated(reason)

    def _session_invalidated(self, reason):
        if interrupt := self.on_disconnect:
            interrupt(reason)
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
        """保存交易接口操作失败的审计信息。"""
        self.record_failure(
            (event_id or uuid4().hex, operation, outcome, symbol, order_id, message, clock_now_iso(tz=UTC))
        )

        self.changed(AccountEvent.FAILURE)

    @contextmanager
    def order_set(self, *, reset=False):
        """与资产同批读取委托，完整时跳过，柜台重置时强制重建。"""
        if self.complete and not reset:
            yield None
            return
        try:
            yield self.order_version
        except (ValueError, TypeError, KeyError, RuntimeError):
            self.orders_uncertain("委托截面不完整，等待重新同步")
            raise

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
        self._deliver_effects(effects)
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
        self._deliver_effects(effects)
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
        return self.accept_trade(trade, (unit, cash_stock, require_close_split), order)

    def accept_trade(self, trade: Trade, terms: str | tuple, order: Order | None = None) -> bool:
        """钱包与合约成交共用入账和变更交付。"""
        report = (order, clock_now_iso(tz=UTC)) if order is not None else None
        delivered, effects = self.record_trade(trade, terms, report)
        self._deliver_effects(effects)
        return delivered

    def stock_report(self, row, *, live=False):
        """统一客户委托号和交易所委托号，仅实时回报驱动入账。"""
        fact, effects = super().stock_report(row, clock_now_iso(tz=UTC) if live else None)
        self._deliver_effects(effects)
        return fact

    def stock_reports(self, rows, key=None):
        """查询结果与实时回报共用身份规则。"""
        facts, effects = super().stock_reports(rows, key)
        self._deliver_effects(effects)
        return facts

    def index_order_identities(self, orders):
        """补齐身份后自动交付已能归属的成交。"""
        self._deliver_effects(super().index_order_identities(orders))

    def wallet_snapshot(self, wallet, funds, details, revision, scope):
        """仅发布实际采纳的账户基准。"""
        view = super().wallet_snapshot(wallet, funds, details, revision, scope)
        if view is not None:
            self.changed(AccountEvent.BALANCE)
        return view

    def wallet_update(self, balances, positions, time, order):
        """钱包变更由账本决定是否采纳。"""
        if super().wallet_update(balances, positions, time, order):
            self.changed(AccountEvent.BALANCE)
            return True
        return False

    def _deliver_effects(self, wake: bool | None) -> None:
        """仅在账本发生变化时唤醒观察者。"""
        if wake is not None:
            self.orders_changed(wake)

    @contextmanager
    def sending_order(self, symbol: str, reservation: int | None) -> Iterator[None]:
        """标记交易接口发送窗口，退出时处理尚未归属的回报。"""
        execution = self.begin_send(symbol, reservation)
        try:
            yield
        finally:
            self.orders_changed(self.end_send(symbol, execution))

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
        stamp = clock_now(tz=UTC)
        update = (
            (stamp.isoformat(), stamp.timestamp() * 1000),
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
        self._deliver_effects(self.submitted(symbol, token, order, clock_now_iso(tz=UTC)))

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
        terminal = self.remember_metadata(
            (symbol, order_id),
            (
                context.pop("execution_id", None),
                metadata.get("intent_id"),
                metadata.get("parent_order_id"),
                metadata.get("position_side"),
                (symbol, context),
            ),
        )
        self.changed(AccountEvent.ORDER)
        return terminal

    def accept_confirmation(self, key, report, watermark, *, project):
        """接纳柜台查询结果并返回成交补查要求。"""
        _, terminal, repair, effects = self.confirm_order(key, report, watermark, clock_now_iso(tz=UTC), project)
        self._deliver_effects(effects)
        return terminal, repair
