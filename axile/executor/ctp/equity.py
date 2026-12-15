"""仅供页面展示的 CTP 持仓和权益。监控线程消费回报，不访问柜台。"""

from __future__ import annotations

from collections import deque
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from datetime import datetime
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.ctp.accounting import CLOSE, CLOSING, YESTERDAY, apply_fill, snapshot_row
from axile.executor.ctp.quote_validation import valuation_quote_error
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import OrderDirection, UnifiedOrder
from axile.executor.position_attributes import native_number
from axile.server._native._simulation import AccountLedger


@dataclass(frozen=True, slots=True)
class _Price:
    last_price: float
    timestamp: int
    update_time: str | None


@dataclass(slots=True)
class _Market:
    multiple: float | None = None
    snapshot: _Price | None = None


def _snapshot_price(pos: Position, day: str) -> _Price | None:
    extra = pos.extra
    price = native_number(extra.get("last_price"))
    quote_day = extra.get("quote_trading_day")
    update_time = extra.get("quote_update_time")
    if not quote_day and update_time:
        quote_day = update_time[:10].replace("-", "")
    if price and price > 0 and quote_day == day:
        return _Price(price, extra.get("quote_timestamp") or 0, update_time)
    return None


def _position(row: tuple, prices: dict[str, _Price | None]) -> dict:
    symbol, long, quantities, amounts, closed, valid = row
    volume, today, yesterday, frozen, available = quantities
    value, cost, average, daily, pnl = amounts
    quote = prices[symbol] if valid else None
    return {
        "symbol": symbol,
        "direction": PositionDirection.LONG.value if long else PositionDirection.SHORT.value,
        "volume": volume,
        "available_volume": available,
        "market_value": value,
        "price": quote.last_price if quote else None,
        "quote_time": quote.update_time if quote else None,
        "closed": closed,
        "daily_holding_pnl": daily,
        "pnl": pnl,
        "extra": {
            "long_td" if long else "short_td": today,
            "long_yd" if long else "short_yd": yesterday,
            "position_attributes": {
                "today_volume": today,
                "short_frozen" if long else "long_frozen": frozen,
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
        self._markets: dict[str, _Market] = {}
        self._projected = False
        self._ledger: AccountLedger | None = None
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

    def _apply(self, fill: tuple, instruments: Mapping[str, InstrumentRecord]) -> bool:
        symbol, exchange, direction, offset, size, raw_price = fill
        price = native_number(raw_price)
        if not price or price <= 0:
            return False
        instrument = instruments.get(symbol)
        if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
            return False
        if offset == CLOSE and exchange in ("SHFE", "INE"):
            offset = YESTERDAY
        if not apply_fill(self._ledger, symbol, direction, offset, size, price):
            return False
        if symbol not in self._markets:
            self._markets[symbol] = _Market()
        return True

    def _restore(self, assets: UnifiedAccountAssets) -> None:
        rows = []
        markets = {}
        for pos in assets.positions:
            snapshot = _snapshot_price(pos, self.day)
            rows.append(snapshot_row(pos, self.day, snapshot.last_price if snapshot else None))
            markets[pos.symbol] = _Market(pos.extra["volume_multiple"], snapshot)
        ledger = AccountLedger(assets.total_asset, rows)
        if self._ledger is not None and not self._ledger.matches(ledger):
            return
        self.assets = assets
        self._observed_at = datetime.fromisoformat(assets.update_time).astimezone(ZoneInfo("Asia/Shanghai")).isoformat()
        self._ledger = ledger
        self._markets = markets
        self._traded = _traded_volume(assets)
        self._projected = self._reconciling = False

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
        self._restore(assets)

    def consume(self, instruments: Mapping[str, InstrumentRecord]) -> None:
        """只在监控线程处理本批事件，未对齐的快照不覆盖本地账。"""
        if self._ledger is None:
            self._restore(self.assets)
        events = self.events
        if events is None:
            return
        assert self._ledger is not None
        for _ in range(len(events)):
            event = events.popleft()
            if isinstance(event, EquityObservation):
                self._reconcile(event.assets, event.missing)
            elif len(event) == 2:
                key, change = event
                self._ledger.freeze(*key, change)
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
    def _resolve_multiple(row: _Market, instrument: InstrumentRecord | None) -> bool:
        if row.multiple is None:
            if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
                return False
            multiple = native_number(getattr(instrument, "VolumeMultiple", None))
            if multiple and multiple > 0:
                row.multiple = multiple
        return True

    def _price(self, symbol: str, row: _Market, quote: Any, closed: bool, limit: float, fresh: bool) -> _Price | None:
        """只缓存同交易日的有效最新价。盘中继续严格要求新鲜行情。"""
        last = self._last.get(symbol)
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
            self._last[symbol] = last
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
        limit = now.timestamp() * 1000
        prices = {}
        marks = {}
        account_day = self.assets.extra.get("trading_day") or self.day
        for symbol, market in self._markets.items():
            if not self._resolve_multiple(market, instruments.get(symbol)):
                return {"status": "refresh"}
            state = session(symbol)
            valid_day = state != "expired" and account_day == self.day
            closed = state == "closed" and valid_day
            quote = quotes.get(symbol)
            fresh = ready and quote is not None and quote_error(quote) is None
            price = self._price(symbol, market, quote, closed, limit, fresh) if valid_day else None
            prices[symbol] = price
            marks[symbol] = (price.last_price if price else None, market.multiple, closed, valid_day)
        assert self._ledger is not None
        equity, rows, expired, frozen = self._ledger.mark(marks)
        return {
            "status": "ok",
            "base": self.assets.total_asset,
            "available": self.assets.available_cash,
            "observed_at": self._observed_at,
            "equity": equity,
            "positions": [_position(row, prices) for row in rows],
            "projected": self._projected or self._reconciling or frozen,
            "reconciling": self._reconciling,
            "expired": expired,
        }
