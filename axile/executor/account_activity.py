"""账户活动记录与查询范围。"""

from __future__ import annotations

from datetime import UTC
from typing import TYPE_CHECKING
from uuid import uuid4

from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.unified_order import Trade, Order

if TYPE_CHECKING:
    from axile.server._native._trading import AccountLedger


class ActivityAdapter:
    """为账本中的连接历史补充渠道查询信息。"""

    def __init__(self, ledger: AccountLedger) -> None:
        self._ledger = ledger

    def observe_order(self, order: Order) -> None:
        """记录单独查询的历史委托，保留实时回报的优先级。"""
        self._ledger.observe_order(order)

    def observe_trade(self, trade: Trade, *, historical: bool = False) -> None:
        """补全成交展示字段，历史查询不改变持仓。"""
        self._ledger.observe_trade(trade, historical)

    def order_trades(self, symbol: str, order_id: str) -> list[Trade]:
        """按委托读取已归属的逐笔成交。"""
        return self._ledger.order_trades((symbol, order_id))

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
        self._ledger.record_failure(
            (event_id or uuid4().hex, operation, outcome, symbol, order_id, message, clock_now_iso(tz=UTC))
        )

    def symbols(self) -> list[str]:
        """列出本次连接已观测的品种。"""
        return self._ledger.activity_symbols()

    def mark_query(self, symbol: str | None, *, scope: str, errors: list[str]) -> None:
        """记录最近一次查询的范围、错误和时间。"""
        self._ledger.mark_query(symbol or "", (scope, errors, clock_now_iso(tz=UTC)))

    def snapshot(self, symbol: str | None = None) -> dict:
        """投影活动窗口，包含截断标记与查询范围。"""
        orders, trades, failures, started, capacity, dropped, query = self._ledger.activity_snapshot(symbol)
        scope, errors, queried_at = query or ("本次连接观测记录，尚未核对渠道记录", [], None)
        names = ("event_id", "operation", "outcome", "symbol", "order_id", "message", "time")
        return {
            "orders": orders,
            "trades": trades,
            "failures": [dict(zip(names, row, strict=True)) for row in failures],
            "started_at": started,
            "capacity": capacity,
            "dropped": dropped,
            "scope": scope,
            "errors": errors,
            "queried_at": queried_at,
        }
