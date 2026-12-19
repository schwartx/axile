"""股票账户的回报去重、可卖检查和资产核对。"""

from __future__ import annotations

from datetime import UTC, datetime, time, timedelta
from typing import Literal, override

from axile.common.china_stock import SHANGHAI, STOCK_REGULAR_WINDOWS, STOCK_SPECIAL_WINDOWS, stock_phase
from axile.common.trading_calendar import is_trading_day
from axile.executor.abstract_executor.base import Broker
from axile.executor.account_estimate import estimate_last
from axile.executor.account_orders import AccountEvent
from axile.executor.algorithms.utils.clock import clock_monotonic, clock_now, clock_now_iso
from axile.executor.ledger_codec import encode_fields
from axile.executor.position_attributes import native_number
from axile.executor.quota import dispatch
from axile.server._native._trading import AccountAssets, Order, Trade


class GMAccount(Broker):
    """通过策略桥查询，账户侧独占持仓、成交和委托状态。"""

    def _stock_tick(self, quote):
        if (price := native_number(quote.last_price)) is not None:
            self.ledger.stock_tick(quote.symbol, price, quote.timestamp, quote.update_time)
            self.quote_received()

    def estimate_equity(self, *, subscribed: bool = True) -> dict[str, object] | None:
        """按需订阅持仓行情并读取账本估值。"""
        from axile.executor.gm.core.bridge_context import get_gm_strategy_runtime_context

        context = get_gm_strategy_runtime_context()
        if context is None or context.account_id != self.account_id:
            return None
        wanted = set(self.ledger.symbols) if subscribed and self.ledger.valid else set()
        context.equity.select(wanted, self._stock_tick, self.ledger.clear_stock_ticks)

        if not subscribed:
            return None
        now = clock_now(tz=SHANGHAI)
        closed = stock_phase(now) in {"closed", "opening_wait", "after_hours"} or is_trading_day(now.date()) is False
        deadlines = []
        if wanted:
            for start, end, *_ in (*STOCK_REGULAR_WINDOWS, *STOCK_SPECIAL_WINDOWS.values()):
                for boundary in (start, end):
                    point = datetime.combine(now.date(), time.fromisoformat(boundary), tzinfo=SHANGHAI)
                    if point <= now:
                        point += timedelta(days=1)
                    deadlines.append(point.timestamp())
        result = estimate_last(self.account_orders, {}, stock=True, closed=closed)
        if result.get("valid_until") is not None:
            deadlines.append(result["valid_until"])
        if deadlines:
            result["valid_until"] = min(deadlines)
        return result

    def get_account_assets(self, *, positions: Literal["local", "broker"] = "broker") -> AccountAssets:
        """获取账户资产，持仓与资金查询共用执行剩余时间。"""
        if not self.account_id:
            raise ValueError("账户ID未初始化")

        deadline = self.controller.deadline if self.controller else None

        def query_timeout() -> float:
            if deadline is None:
                return 10.0
            remaining = deadline - clock_monotonic()
            if remaining <= 0:
                raise TimeoutError("GM 资产查询已到截止时间")
            return min(10.0, remaining)

        if positions == "local":
            revision = self.ledger.revision
            total, available, diagnostics = self._query_cash(query_timeout())
            return self.account_orders.refresh_cash(
                revision,
                total,
                available,
                cash_balance=(diagnostics["order_frozen"], diagnostics["market_value"]),
                raw=encode_fields(diagnostics),
            )

        if self.ledger.execution is not None:
            return self.read_execution_assets(self.account_execution_id or self.ledger.execution)
        execution = self.account_execution_id
        if not self.ledger.complete:
            watermark = self.ledger.order_version
            orders = dispatch(self, "query_order", lambda: self._query_order_records(timeout=query_timeout()))
            self.account_orders.replace(orders, watermark, drop_missing=True)
        revision = self.ledger.revision
        fills = dispatch(self, "query_trades", lambda: self._query_trade_records(timeout=query_timeout()))
        assets = self._query_assets(query_timeout)
        self.account_orders.remember_assets(assets, execution, revision=revision, confirmed=fills)
        return assets

    def _identify[T: (Order, Trade)](self, row: T) -> T:
        fact, effects = self.ledger.stock_report(row)
        self.account_orders.deliver(effects)
        return fact

    def _accept_order(self, order: Order) -> Order:
        if order.account_id != self.account_id:
            return order
        order, effects = self.ledger.stock_report(order, clock_now_iso(tz=UTC))
        self.account_orders.deliver(effects)
        return order

    def record_trade(self, trade: Trade) -> bool:
        """股票买入记今仓并冻结，执行期间以账本可卖量为准。"""
        return self.accept_trade(trade) is not None

    def accept_trade(self, trade: Trade) -> Trade | None:
        """将同一份规范化成交交给账本及外部回调。"""
        if trade.account_id != self.account_id:
            return None
        trade, effects = self.ledger.stock_report(trade, clock_now_iso(tz=UTC))
        self.account_orders.deliver(effects)
        if trade is not None:
            self.account_orders.changed(AccountEvent.TRADE)
        return trade

    @override
    def _query_trades_impl(self, symbol: str, order_id: str) -> list[Trade]:
        """获取指定订单的成交明细."""
        rows = self._query_trade_records()
        canonical = self.ledger.client_order_id(symbol, "", order_id)
        return [trade for trade in rows if trade.symbol == symbol and trade.order_id == canonical]

    def _sell_validator(self, symbol, volume, validator):
        broker = None
        if self.ledger.sell_requires_query():
            broker = self._get_available_long_volume(symbol)
            self.ledger.check_sell(symbol, volume, broker)

        def validate():
            self.ledger.check_sell(symbol, volume, broker)
            if validator is not None:
                validator()

        return validate
