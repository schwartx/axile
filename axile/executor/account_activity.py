"""账户连接内的委托、成交及操作失败记录，不依赖 execution 生命周期。"""

from __future__ import annotations

from collections import OrderedDict, defaultdict
from collections.abc import Iterator
from threading import RLock
from typing import Any
from uuid import uuid4

from axile.common.serialization import copy_data
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.executor.order_observation import merge_order, merge_trade, needs_trade_average, with_trade_average


class AccountActivityBook:
    """保留有界观测记录；相同成交去重，迟到委托不能复活或降低累计成交量。"""

    def __init__(self, ledger: Any, lock: RLock, capacity: int = 2000) -> None:
        self._lock = lock
        self._ledger = ledger
        self._capacity = capacity
        self._orders: OrderedDict[tuple[str, str], UnifiedOrder] = OrderedDict()
        self._extensions: OrderedDict[tuple[str, ...], tuple[dict, Any, int]] = OrderedDict()
        self._failures: OrderedDict[str, dict] = OrderedDict()
        self.version = 0
        self.started_at = clock_now_iso()
        self.dropped = False
        self.queries: dict[str, dict] = {}

    def observe_order(self, order: UnifiedOrder) -> None:
        """复制最新委托状态，不持有渠道提供的可变对象。"""
        with self._lock:
            key = order.symbol, order.order_id
            previous = self._orders.get(key)
            if previous is not None:
                if previous.is_completed() and not order.is_completed():
                    return
                if previous.filled_volume > order.filled_volume:
                    return
            self._orders[key] = merge_order(previous, order)
            self._orders.move_to_end(key)
            self._trim(self._orders)

    def reset(self) -> None:
        """保留分发器绑定的观察者，丢弃旧连接的全部记录。"""
        with self._lock:
            self._orders.clear()
            self._extensions.clear()
            self._failures.clear()
            self.queries.clear()
            self.started_at = clock_now_iso()
            self.dropped = False
            self.version += 1

    def _trade(self, key: tuple[str, ...]) -> TradeRecord:
        extra, conversion, _ = self._extensions[key]
        order_id, time, volume, price, value = self._ledger.fill_fields(key)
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

    def observe_trade(self, trade: TradeRecord, *, historical: bool = False) -> None:
        if not trade.trade_id or trade.trade_volume <= 0:
            return
        with self._lock:
            key = _key(trade)
            if historical and key in self._extensions:
                return
            old = self._trade(key) if key in self._extensions else None
            merged = merge_trade(old, trade)
            if old == merged and self._extensions[key][2] != 0:
                return
            self._ledger.store_fill(
                key, (merged.order_id, merged.trade_time, merged.trade_volume, merged.trade_price, merged.trade_value)
            )
            self.version += 1
            self._extensions[key] = merged.extra, merged.value_conversion, 0 if historical else self.version
            if len(self._extensions) > self._capacity:
                removed, _ = self._extensions.popitem(last=False)
                self._ledger.forget_fill(removed)
                self.dropped = True

    def reconcile_trades(self, rows: list[TradeRecord], symbol: str, order_id: str, since: int) -> list[TradeRecord]:
        """查询只覆盖返回的成交，另合入查询期间同单回报。历史页面记录不能证明查询完整。"""
        with self._lock:
            result = {_key(t): t for t in rows}
            for key, (_, _, version) in self._extensions.items():
                if version <= since:
                    continue
                trade = self._trade(key)
                if key in result or (trade.symbol == symbol and trade.order_id == order_id):
                    result[key] = copy_data(trade, deep=True)
            return list(result.values())

    def enrich_orders(self, orders: list[UnifiedOrder]) -> tuple[list[UnifiedOrder], int]:
        """同一成交快照投影所有委托，并返回对应版本。"""
        with self._lock:
            return self._enrich_orders(orders), self.version

    def _records(self) -> Iterator[TradeRecord]:
        return (self._trade(key) for key in self._extensions)

    def _enrich_orders(self, orders: list[UnifiedOrder]) -> list[UnifiedOrder]:
        if not any(needs_trade_average(order) for order in orders):
            return [with_trade_average(order, ()) for order in orders]
        if len(orders) == 1:
            return [with_trade_average(orders[0], self._records())]
        trades: dict[tuple[str, str], list[TradeRecord]] = defaultdict(list)
        for trade in self._records():
            trades[trade.symbol, trade.order_id].append(trade)
        return [with_trade_average(order, trades.get((order.symbol, order.order_id), ())) for order in orders]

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
        """记录操作失败；消息由适配层提供，不直接公开异常或原始载荷。"""
        with self._lock:
            identity = event_id or uuid4().hex
            if identity in self._failures:
                return
            self._failures[identity] = {
                "event_id": identity,
                "operation": operation,
                "outcome": outcome,
                "symbol": symbol,
                "order_id": order_id,
                "message": message,
                "time": clock_now_iso(),
            }
            self._trim(self._failures)

    def symbols(self) -> list[str]:
        """返回连接内已观测到的品种，不能视为账户全部历史品种。"""
        with self._lock:
            return sorted({key[0] for key in self._orders} | {key[0] for key in self._extensions})

    def mark_query(self, symbol: str | None, *, scope: str, errors: list[str]) -> None:
        """保存每个查询范围的独立核对结果，局部核对不能提升全账户完整性。"""
        with self._lock:
            self.queries[symbol or ""] = {"scope": scope, "errors": errors, "queried_at": clock_now_iso()}

    def snapshot(self, symbol: str | None = None) -> dict:
        """复制当前查询范围的观测，不触发网络请求。"""
        with self._lock:
            return {
                "orders": self._enrich_orders(
                    [o for o in self._orders.values() if symbol is None or o.symbol == symbol]
                ),
                "trades": [copy_data(t, deep=True) for t in self._records() if symbol is None or t.symbol == symbol],
                "failures": [dict(f) for f in self._failures.values() if symbol is None or f["symbol"] == symbol],
                "started_at": self.started_at,
                "capacity": self._capacity,
                "dropped": self.dropped,
                **self.queries.get(
                    symbol or "", {"scope": "本次连接观测记录，尚未核对渠道记录", "errors": [], "queried_at": None}
                ),
            }

    def _trim(self, rows: OrderedDict) -> None:
        while len(rows) > self._capacity:
            self.dropped = True
            rows.popitem(last=False)


def _key(trade: TradeRecord) -> tuple[str, ...]:
    return (
        trade.symbol,
        str(trade.extra.get("trading_day", "")),
        str(trade.extra.get("exchange_id", "")),
        trade.trade_id,
    )
