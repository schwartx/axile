"""账户活动记录的渠道模型转换。"""

from __future__ import annotations

from copy import deepcopy
from typing import TYPE_CHECKING
from uuid import uuid4

from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.unified_order import OrderDirection, OrderType, TradeRecord, UnifiedOrder

if TYPE_CHECKING:
    from axile.server._native._simulation import AccountLedger


def order_row(order: UnifiedOrder) -> tuple:
    fields = (
        order.direction,
        order.order_type,
        order.volume,
        order.price,
        order.status,
        order.filled_volume,
        order.avg_price,
        order.create_time,
        order.update_time,
    )
    return (order.symbol, order.order_id), fields, deepcopy((order.extra, order.value_conversion))


def decode_order(row: tuple) -> UnifiedOrder:
    (symbol, order_id), fields, extension = row
    direction, kind, volume, price, status, filled, avg, created, updated = fields
    extra, conversion = deepcopy(extension)
    return UnifiedOrder(
        symbol=symbol,
        order_id=order_id,
        direction=OrderDirection(direction),
        order_type=OrderType(kind),
        volume=volume,
        price=price,
        status=status,
        filled_volume=filled,
        avg_price=avg,
        create_time=created,
        update_time=updated,
        extra=extra,
        value_conversion=conversion,
    )


def _trade_row(trade: TradeRecord) -> tuple:
    key = (
        trade.symbol,
        str(trade.extra.get("trading_day", "")),
        str(trade.extra.get("exchange_id", "")),
        trade.trade_id,
    )
    fields = trade.order_id, trade.trade_time, trade.trade_volume, trade.trade_price, trade.trade_value
    return key, fields, deepcopy((trade.extra, trade.value_conversion))


def _decode_trade(row: tuple) -> TradeRecord:
    key, (order_id, time, volume, price, value), extension = row
    extra, conversion = deepcopy(extension)
    return TradeRecord(
        symbol=key[0],
        trade_id=key[3],
        order_id=order_id,
        trade_time=time,
        trade_volume=volume,
        trade_price=price,
        trade_value=value,
        extra=extra,
        value_conversion=conversion,
    )


class ActivityAdapter:
    def __init__(self, ledger: AccountLedger) -> None:
        self._ledger = ledger

    @property
    def version(self) -> int:
        return self._ledger.activity_version

    def observe_order(self, order: UnifiedOrder) -> None:
        self._ledger.observe_order(order_row(order))

    def observe_trade(self, trade: TradeRecord, *, historical: bool = False) -> None:
        self._ledger.observe_trade(_trade_row(trade), historical)

    def reconcile_trades(self, rows: list[TradeRecord], symbol: str, order_id: str, since: int) -> list[TradeRecord]:
        trades = self._ledger.reconcile_trades([_trade_row(t) for t in rows], (symbol, order_id), since)
        return [_decode_trade(row) for row in trades]

    def enrich_order(self, order: UnifiedOrder) -> UnifiedOrder:
        return decode_order(self._ledger.enrich_order(order_row(order)))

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
        self._ledger.record_failure(
            (event_id or uuid4().hex, operation, outcome, symbol, order_id, message, clock_now_iso())
        )

    def symbols(self) -> list[str]:
        return self._ledger.activity_symbols()

    def mark_query(self, symbol: str | None, *, scope: str, errors: list[str]) -> None:
        self._ledger.mark_query(symbol or "", (scope, errors, clock_now_iso()))

    def snapshot(self, symbol: str | None = None) -> dict:
        orders, trades, failures, started, capacity, dropped, query = self._ledger.activity_snapshot(symbol)
        scope, errors, queried_at = query or ("本次连接观测记录，尚未核对渠道记录", [], None)
        names = ("event_id", "operation", "outcome", "symbol", "order_id", "message", "time")
        return {
            "orders": [decode_order(row) for row in orders],
            "trades": [_decode_trade(row) for row in trades],
            "failures": [dict(zip(names, row, strict=True)) for row in failures],
            "started_at": started,
            "capacity": capacity,
            "dropped": dropped,
            "scope": scope,
            "errors": errors,
            "queried_at": queried_at,
        }
