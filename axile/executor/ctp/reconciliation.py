"""CTP 展示账本的回报与快照对账。回调只登记事件，估值只在监控线程执行。"""

from collections import OrderedDict
from collections.abc import Callable, Mapping
from datetime import date
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.algorithms.utils import clock_now
from axile.executor.ctp.equity import EquityBasis, EquityObservation
from axile.executor.ctp_product_sessions import ctp_valuation_session, get_ctp_product_sessions
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import UnifiedAccountAssets
from axile.executor.models.unified_order import UnifiedOrder
from axile.executor.position_attributes import native_number
from axile.executor.trading_calendar import TradingCalendar


class CtpValuation:
    """仅接收交易会话已经拥有的数据，不持有执行器或访问柜台。"""

    def __init__(self) -> None:
        self._basis: EquityBasis | None = None
        self._trades: set[tuple] = set()
        self.revision = 0
        self._orders: dict[tuple, UnifiedOrder] = {}
        self._done: OrderedDict[tuple, None] = OrderedDict()
        self._gap: dict[tuple, float] = {}
        self._waiting: set[tuple] = set()
        self._covered: dict[tuple, float] = {}

    def invalidate(self) -> None:
        """无法继续推算时等待下一份完整快照。"""
        self._basis = None
        self.revision += 1

    def observe_snapshot(self, assets: UnifiedAccountAssets, day: str, revision: int) -> None:
        """只接收未跨越交易回报的完整快照。"""
        basis = self._basis
        events = basis.events if basis else None
        if revision == self.revision:
            if basis is None or events is None or basis.day != day:
                # 首次建账前已经确认的成交，不能再计入新基准。
                for key in self._waiting:
                    self._covered[key] = self._gap[key]
                self._waiting.clear()
                self._basis = EquityBasis(assets, day)
            else:
                missing = sum(self._gap[key] - self._covered.get(key, 0) for key in self._waiting)
                events.append(EquityObservation(assets, missing))

    def _adjust_gap(self, key: tuple, change: float) -> float:
        """正数为缺少成交明细，负数为成交先到。配对完成后不留订单历史。"""
        gap = self._gap.get(key, 0) + change
        if gap:
            self._gap[key] = gap
        else:
            self._gap.pop(key, None)
        if gap > self._covered.get(key, 0):
            self._waiting.add(key)
        else:
            self._waiting.discard(key)
        return gap

    def observe_order(self, key: tuple, order: UnifiedOrder) -> None:
        """登记累计成交和未完成平仓单的冻结变化。"""
        if not key[2]:
            return
        previous = self._orders.get(key)
        filled = order.filled_volume - (previous.filled_volume if previous else 0)
        if filled < 0 or key in self._done:
            return
        before = previous.remaining_volume if previous else 0
        after = order.remaining_volume if order.is_active() else 0
        if order.is_active():
            self._orders[key] = order
        elif order.is_completed():
            self._orders.pop(key, None)
            # 与账户委托簿相同，只保留近期终态，避免迟到的挂单再次冻结持仓。
            self._done[key] = None
            if len(self._done) > 4096:
                self._done.popitem(last=False)
        else:
            return
        if not filled and before == after:
            return
        opening = order.extra.get("offset_flag") == td.THOST_FTDC_OF_Open
        if not filled and opening:
            return
        gap = self._gap.get(key, 0)
        new_gap = self._adjust_gap(key, filled) if filled else gap
        if self._basis and not opening:
            # 先到的成交已经释放了对应的冻结量。
            change = max(0, after + min(0, new_gap)) - max(0, before + min(0, gap))
            self._basis.freeze(order, change)
        self.revision += 1

    def observe_trade(self, order_key: tuple, row: Any, day_id: str) -> None:
        """只保留回报原始字段，不等待委托关联，不在交易线程估值。"""
        day, exchange, _ = order_key
        identity = str(getattr(row, "TradeID", "") or "").strip()
        symbol = getattr(row, "InstrumentID", "")
        direction = getattr(row, "Direction", "")
        size = native_number(getattr(row, "Volume", None))
        if not (identity and exchange and symbol and day == day_id and size and size > 0):
            self.invalidate()
            return
        key = day, exchange, symbol, identity, direction
        if key in self._trades:
            return
        self._trades.add(key)
        self.revision += 1
        basis = self._basis
        if order_key[2]:
            covered = self._covered.pop(order_key, 0)
            if covered > size:
                self._covered[order_key] = covered - size
            gap = self._adjust_gap(order_key, -size)
            if covered:
                if size > covered:
                    self._basis = None
                return
            order = self._orders.get(order_key)
            if gap < 0 and basis and order:
                basis.freeze(order, max(-size, gap))
        events = basis.events if basis else None
        if events is not None:
            events.append(
                (symbol, exchange, direction, getattr(row, "OffsetFlag", ""), size, getattr(row, "Price", None))
            )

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

        def session(symbol: str) -> str:
            if basis.day != day:
                return "expired"
            instrument = instruments.get(symbol)
            sessions = get_ctp_product_sessions(
                getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", "")
            )
            return ctp_valuation_session(
                sessions, now, date.fromisoformat(basis.day), lambda day: calendar.is_open(calendar_id, day)
            )

        result = basis.estimate(
            instruments,
            cache.copy(),
            quote_error,
            session,
            now,
            ready,
        )
        if self._basis is not basis or revision != self.revision:
            return {"status": "quotes"}
        if self._waiting and result["status"] == "ok":
            result["reconciling"] = True
            result["projected"] = True
        return result
