"""CTP 展示账本的回报与快照对账。回调只登记事件，估值只在监控线程执行。"""

from collections.abc import Callable, Mapping
from datetime import date
from typing import Any
from zoneinfo import ZoneInfo

from axile.executor.algorithms.utils import clock_now
from axile.executor.ctp.accounting import CLOSING, OPEN
from axile.executor.ctp.equity import EquityBasis, EquityObservation
from axile.executor.ctp_product_sessions import ctp_valuation_session, get_ctp_product_sessions
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, UnifiedOrder
from axile.executor.position_attributes import native_number
from axile.executor.trading_calendar import TradingCalendar
from axile.server._native._simulation import AccountReports


class CtpValuation:
    """仅接收交易会话已经拥有的数据，不持有执行器或访问柜台。"""

    def __init__(self) -> None:
        self._basis: EquityBasis | None = None
        self._reports = AccountReports()
        self.revision = 0

    def invalidate(self) -> None:
        """无法继续推算时等待下一份完整快照。"""
        self._basis = None
        self.revision += 1

    def observe_snapshot(self, assets: UnifiedAccountAssets, day: str, revision: int) -> None:
        """只接收未跨越交易回报的完整快照。"""
        basis = self._basis
        events = basis.events if basis else None
        if revision != self.revision:
            return
        if basis is None or events is None or basis.day != day:
            self._reports.cover(day)
            self._basis = EquityBasis(assets, day)
        else:
            events.append(EquityObservation(assets, self._reports.missing))

    def observe_order(self, key: tuple, order: UnifiedOrder) -> None:
        """登记累计成交和未完成平仓单的冻结变化。"""
        if not key[2]:
            return
        active = order.is_active()
        if not active and not order.is_completed():
            return
        offset = order.extra.get("offset_flag")
        closing = (order.symbol, order.direction == OrderDirection.SELL) if offset in CLOSING else None
        change = self._reports.order(
            key, order.filled_volume, order.remaining_volume if active else None, offset == OPEN, closing
        )
        if change is None:
            return
        events = self._basis.events if self._basis else None
        if change and closing and events is not None:
            events.append((*closing, change))
        self.revision += 1

    def observe_trade(self, order_key: tuple, row: Any, day_id: str) -> None:
        """只保留回报原始字段，不等待委托关联，不在交易线程估值。"""
        day, exchange, _ = order_key
        identity = str(getattr(row, "TradeID", "") or "").strip()
        symbol = getattr(row, "InstrumentID", "")
        direction = str(getattr(row, "Direction", "") or "")
        size = native_number(getattr(row, "Volume", None))
        if not (identity and exchange and symbol and day == day_id and size and size > 0):
            self.invalidate()
            return
        result = self._reports.trade(order_key, identity, symbol, direction, size)
        if result is None:
            return
        self.revision += 1
        covered, freeze = result
        if covered:
            if size > covered:
                self._basis = None
            return
        events = self._basis.events if self._basis else None
        if events is not None:
            fill = (symbol, exchange, direction, getattr(row, "OffsetFlag", ""), size, getattr(row, "Price", None))
            if freeze:
                # 本批消费不能只看到解冻、看不到与它配对的成交。
                events.extend((freeze, fill))
            else:
                events.append(fill)

    def estimate(
        self,
        subscribed: bool,
        day: str,
        instruments: Mapping[str, InstrumentRecord],
        cache: dict,
        quote_error: Callable,
        ready: bool,
        calendar: TradingCalendar,
        calendar_id: str,
    ) -> dict[str, object] | None:
        """空闲监控线程只读现有行情，不修改执行持仓。"""
        revision = self.revision
        basis = self._basis
        if not basis:
            return {"status": "refresh"}
        # 没有订阅时只归并积压的成交，不复制行情、不估值。
        if not subscribed:
            if basis.events:
                basis.consume(instruments)
            return None
        now = clock_now(tz=ZoneInfo("Asia/Shanghai"))

        trading_day = date.fromisoformat(day) if basis.day == day else None

        def is_open(d: date) -> bool | None:
            return calendar.is_open(calendar_id, d)

        def session(symbol: str) -> str:
            if trading_day is None:
                return "expired"
            instrument = instruments.get(symbol)
            sessions = get_ctp_product_sessions(
                getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", "")
            )
            return ctp_valuation_session(sessions, now, trading_day, is_open)

        result = basis.estimate(
            instruments,
            cache,
            quote_error,
            session,
            now,
            ready,
        )
        if self._basis is not basis or revision != self.revision:
            return {"status": "quotes"}
        if self._reports.missing and result["status"] == "ok":
            result = result.copy()
            result["reconciling"] = result["projected"] = True
        return result
