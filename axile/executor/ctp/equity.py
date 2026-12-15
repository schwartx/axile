"""仅供页面展示的 CTP 持仓和权益。监控线程消费回报，不访问柜台。"""

from __future__ import annotations

from collections import deque
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from datetime import datetime
from math import isclose
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.ctp.accounting import CLOSE, CLOSING, YESTERDAY, apply_fill, from_position, holding_side
from axile.executor.ctp.quote_validation import valuation_quote_error
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, UnifiedOrder
from axile.executor.position_attributes import native_number
from axile.server._native._simulation import ContractPosition, equity


@dataclass(frozen=True, slots=True)
class _Price:
    last_price: float
    timestamp: int
    update_time: str | None


@dataclass(slots=True)
class _Holding:
    symbol: str
    long: bool
    multiple: float | None
    book: ContractPosition
    frozen: float = 0
    snapshot: _Price | None = None
    profit: float | None = None
    day: str = ""

    @classmethod
    def from_snapshot(cls, pos: Position, day: str) -> _Holding:
        extra = pos.extra
        attrs = extra["position_attributes"]
        long = pos.direction == PositionDirection.LONG
        # 参考价只用于展示。保留成交价，不用结算价替代收盘价。
        price = native_number(extra.get("last_price"))
        quote_day = extra.get("quote_trading_day")
        timestamp = extra.get("quote_timestamp") or 0
        snapshot = None
        profit = native_number(attrs.get("position_profit"))
        update_time = extra.get("quote_update_time")
        if not quote_day and update_time:
            quote_day = update_time[:10].replace("-", "")
        if price and price > 0 and quote_day == day:
            snapshot = _Price(price, timestamp, update_time)
        return cls(
            pos.symbol,
            long,
            extra["volume_multiple"],
            from_position(pos, price=snapshot.last_price if snapshot else None, profit=profit),
            pos.volume - pos.available_volume,
            snapshot,
            profit,
            attrs.get("trading_day") or day,
        )

    def mark(self, quote: _Price | None, frozen_change: float, closed: bool) -> dict[str, Any]:
        value, cost, average, daily, pnl = self.book.mark(quote.last_price if quote else None, self.multiple)
        volume, today = self.book.volume, self.book.today
        frozen = max(0, self.frozen + frozen_change)
        if daily is None and closed:
            daily = self.profit
        return {
            "symbol": self.symbol,
            "direction": PositionDirection.LONG.value if self.long else PositionDirection.SHORT.value,
            "volume": volume,
            "available_volume": max(0, volume - frozen),
            "market_value": value,
            "price": quote.last_price if quote else None,
            "quote_time": quote.update_time if quote else None,
            "closed": closed,
            "daily_holding_pnl": daily,
            "pnl": pnl,
            "extra": {
                "long_td" if self.long else "short_td": today,
                "long_yd" if self.long else "short_yd": volume - today if today is not None else None,
                "position_attributes": {
                    "today_volume": today,
                    "short_frozen" if self.long else "long_frozen": frozen,
                    "position_cost": cost,
                    "position_profit": daily,
                    "position_price": average,
                },
            },
        }


def _traded_volume(assets: UnifiedAccountAssets) -> float | None:
    """累计开平手数只增不减，避免净持仓相同的旧快照在后续成交时被误用。"""
    rows = [p.extra["position_attributes"] for p in assets.positions]
    rows.extend(assets.extra.get("closed_position_fees", []))
    total = 0.0
    for attrs in rows:
        if "open_volume" not in attrs or "close_volume" not in attrs:
            return None
        total += attrs["open_volume"] + attrs["close_volume"]
    return total


@dataclass(slots=True)
class EquityObservation:
    """在队列中保留快照与当时已确认但缺少明细的手数。"""

    assets: UnifiedAccountAssets
    missing: float


class EquityBasis:
    """以首次完整快照建账。监控线程按事件顺序对账，只有一致时才切换基准。"""

    def __init__(self, assets: UnifiedAccountAssets, day: str):
        self.day = day
        self._last: dict[str, _Price] = {}
        self.assets = assets
        self.events: deque[tuple | EquityObservation] | None = deque()
        self._frozen: dict[tuple[str, bool], float] = {}
        self._projected = False
        self._rows: dict[tuple[str, bool], _Holding] | None = None
        self._traded: float | None = None
        self._pending: tuple[UnifiedAccountAssets, float] | None = None
        self._reconciling = False

    def freeze(self, order: UnifiedOrder, change: float) -> None:
        """平仓挂单只占用相应方向的可平数量。"""
        if not change or order.extra.get("offset_flag") not in CLOSING:
            return
        events = self.events
        if events is not None:
            events.append(((order.symbol, order.direction == OrderDirection.SELL), change))

    def _freeze(self, key: tuple[str, bool], change: float) -> None:
        total = self._frozen.get(key, 0) + change
        if total:
            self._frozen[key] = total
        else:
            self._frozen.pop(key, None)

    def _apply(self, fill: tuple, instruments: Mapping[str, InstrumentRecord]) -> bool:
        symbol, exchange, direction, offset, size, raw_price = fill
        price = native_number(raw_price)
        if not price or price <= 0:
            return False
        long = holding_side(direction, offset)
        if long is None:
            return False
        instrument = instruments.get(symbol)
        if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
            return False
        assert self._rows is not None
        key = (symbol, long)
        if key not in self._rows:
            self._rows[key] = _Holding(symbol, long, None, ContractPosition(long))
        row = self._rows[key]
        row.profit = None
        if offset == CLOSE and exchange in ("SHFE", "INE"):
            offset = YESTERDAY
        return apply_fill(row.book, size, price, offset, strict=False)

    def _reset(self, assets: UnifiedAccountAssets) -> None:
        self.assets = assets
        self._rows = {
            (p.symbol, p.direction == PositionDirection.LONG): _Holding.from_snapshot(p, self.day)
            for p in assets.positions
        }
        self._traded = _traded_volume(assets)
        self._frozen.clear()
        self._projected = self._reconciling = False

    def _matches(self, assets: UnifiedAccountAssets) -> bool:
        assert self._rows is not None
        if len(assets.positions) != sum(row.book.volume > 0 for row in self._rows.values()):
            return False
        for pos in assets.positions:
            key = pos.symbol, pos.direction == PositionDirection.LONG
            row = self._rows.get(key)
            if not row or row.book.volume != pos.volume:
                return False
            target = _Holding.from_snapshot(pos, self.day)
            if row.book.today is not None and row.book.today != target.book.today:
                return False
            if row.frozen + self._frozen.get(key, 0) != target.frozen:
                return False
            if row.book.has_reference and not target.book.has_reference:
                return False
            if target.multiple:
                cost, expected = row.book.cost(target.multiple), target.book.cost(target.multiple)
                if cost is not None and expected is not None and not isclose(cost, expected, abs_tol=1e-7):
                    return False
        return True

    def _reconcile(self, assets: UnifiedAccountAssets, missing: float = 0) -> None:
        self._pending = None
        self._reconciling = True
        target = _traded_volume(assets)
        if target is not None and self._traded is not None:
            if target < self._traded:
                return
            missing = target - self._traded
        if missing:
            self._pending = assets, missing
            return
        if self._matches(assets):
            self._reset(assets)

    def consume(self, instruments: Mapping[str, InstrumentRecord]) -> None:
        """只在监控线程处理本批事件，未对齐的快照不覆盖本地账。"""
        if self._rows is None:
            self._reset(self.assets)
        events = self.events
        if events is None:
            return
        for _ in range(len(events)):
            event = events.popleft()
            if isinstance(event, EquityObservation):
                self._reconcile(event.assets, event.missing)
            elif len(event) == 2:
                self._freeze(*event)
            elif not self._apply(event, instruments):
                self.events = None
                return
            else:
                self._projected = True
                size = float(event[4])
                if self._traded is not None:
                    self._traded += size
                if self._pending:
                    assets, missing = self._pending
                    self._pending = None
                    if size == missing:
                        self._reconcile(assets)
                    elif size < missing:
                        self._pending = assets, missing - size

    @staticmethod
    def _resolve_multiple(row: _Holding, instrument: InstrumentRecord | None) -> bool:
        if row.multiple is None:
            if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
                return False
            multiple = native_number(getattr(instrument, "VolumeMultiple", None))
            if multiple and multiple > 0:
                row.multiple = multiple
        return True

    def _price(self, row: _Holding, quote: Any, closed: bool, now: datetime, fresh: bool) -> _Price | None:
        """只缓存同交易日的有效最新价。盘中继续严格要求新鲜行情。"""
        last = self._last.get(row.symbol)
        limit = now.timestamp() * 1000
        if row.snapshot and row.snapshot.timestamp <= limit and (not last or row.snapshot.timestamp > last.timestamp):
            last = row.snapshot
        if fresh:
            last = _Price(quote.last_price, quote.timestamp, quote.update_time)
        elif (
            closed
            and quote is not None
            and valuation_quote_error(quote) is None
            and quote.extra.get("trading_day") == self.day
            and 0 < quote.timestamp <= limit
            and (not last or quote.timestamp >= last.timestamp)
        ):
            last = _Price(quote.last_price, quote.timestamp, quote.update_time)
        if last:
            self._last[row.symbol] = last
        return last if closed or fresh else None

    def estimate(
        self,
        instruments: Mapping[str, InstrumentRecord],
        quotes: dict,
        quote_error: Callable,
        session: Callable[[str], str],
        now: datetime,
        ready: bool,
    ) -> dict[str, Any]:
        """按成交及当前有效行情估算。"""
        self.consume(instruments)
        if self.events is None:
            return {"status": "refresh"}
        assert self._rows is not None
        projected = self._projected or self._reconciling or bool(self._frozen)
        positions = []
        changes = []
        expired = False
        account_day = self.assets.extra.get("trading_day") or self.day
        for key, row in self._rows.items():
            if not self._resolve_multiple(row, instruments.get(row.symbol)):
                return {"status": "refresh"}
            state = session(row.symbol)
            valid_day = state != "expired" and account_day == self.day and (not row.day or row.day == self.day)
            expired |= not valid_day
            if not row.book.volume:
                changes.append(row.book.mark(None, row.multiple)[4] if valid_day else None)
                continue
            closed = state == "closed" and valid_day
            quote = quotes.get(row.symbol)
            fresh = ready and quote is not None and quote_error(quote) is None
            price = self._price(row, quote, closed, now, fresh) if valid_day else None
            position = row.mark(price, self._frozen.get(key, 0), closed)
            positions.append(position)
            changes.append(position["pnl"])
        return {
            "status": "ok",
            "base": self.assets.total_asset,
            "available": self.assets.available_cash,
            "observed_at": datetime.fromisoformat(self.assets.update_time)
            .astimezone(ZoneInfo("Asia/Shanghai"))
            .isoformat(),
            "equity": equity(self.assets.total_asset, changes),
            "positions": positions,
            "projected": projected,
            "reconciling": self._reconciling,
            "expired": expired,
        }
