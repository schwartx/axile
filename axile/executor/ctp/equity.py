"""仅供页面展示的 CTP 持仓和权益。监控线程消费回报，不访问柜台。"""

from __future__ import annotations

from collections import deque
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from datetime import datetime
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.ctp.accounting import CLOSE, YESTERDAY, apply_fill, snapshot_row
from axile.executor.ctp.day_close import day_opening
from axile.executor.ctp.quote_validation import valuation_quote_error
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.position_attributes import native_number
from axile.server._native._simulation import AccountLedger

_LONG = PositionDirection.LONG.value
_SHORT = PositionDirection.SHORT.value


@dataclass(slots=True)
class _Price:
    last_price: float
    timestamp: int
    update_time: str | None
    expires_at: int | None = None
    source: str | None = None


@dataclass(slots=True)
class _Market:
    multiple: float | None = None
    snapshot: _Price | None = None
    opening: int = 0
    price: _Price | None = None
    sent: tuple | None = None


def _snapshot_price(pos: Position, day: str) -> _Price | None:
    extra = pos.extra
    price = native_number(extra.get("last_price"))
    quote_day = extra.get("quote_trading_day")
    update_time = extra.get("quote_update_time")
    if not quote_day and update_time:
        quote_day = update_time[:10].replace("-", "")
    # 跨交易日只接纳已核验时段、带开盘失效时间的 CTP 参考价。
    source = extra.get("valuation_source") if extra.get("valuation_reference") else None
    expiry = extra.get("valuation_expires_at") if source in ("ctp_day_close", "ctp_pre_settlement") else None
    if price and price > 0 and (quote_day == day or expiry):
        return _Price(price, extra.get("quote_timestamp") or 0, update_time, expiry, source)
    return None


def _position(row: tuple, markets: dict[str, _Market]) -> dict:
    symbol, long, quantities, amounts, closed, valid = row
    volume, today, yesterday, frozen, available = quantities
    value, cost, average, daily, pnl = amounts
    quote = markets[symbol].price if valid else None
    return {
        "symbol": symbol,
        "direction": _LONG if long else _SHORT,
        "volume": volume,
        "available_volume": available,
        "market_value": value,
        "price": quote.last_price if quote else None,
        "quote_time": quote.update_time if quote else None,
        "closed": closed,
        "daily_holding_pnl": daily,
        "pnl": pnl,
        "extra": {
            **({"valuation_source": quote.source} if quote and quote.source else {}),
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


@dataclass(slots=True)
class _Source:
    """仅保留页面信息和按合约取行情所需的数据。"""

    base: float
    available: float
    observed_at: str
    day: str
    static_balance: float | None
    markets: dict[str, _Market]


class EquityBasis:
    """回调只入队，监控线程将事件交给常驻账本。"""

    def __init__(self, assets: UnifiedAccountAssets, day: str):
        self.day = day
        self._last: dict[str, _Price] = {}
        self.events: deque[tuple | EquityObservation] | None = deque([EquityObservation(assets, 0)])
        self._ledger: AccountLedger | None = None
        self._source: _Source
        self._pending: _Source | None = None
        self._rows: list[dict | None] = []
        self._updates: dict[str, tuple] = {}
        self._result: dict[str, Any] | None = None

    def _adopt(self) -> None:
        assert self._ledger is not None
        if self._pending is None or self._ledger.waiting:
            return
        if not self._ledger.reconciling:
            self._source = self._pending
            self._rows.clear()
            self._updates.clear()
        self._pending = None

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
        if symbol not in self._source.markets:
            self._source.markets[symbol] = _Market()
        self._adopt()
        return True

    def _observe(
        self, assets: UnifiedAccountAssets, missing: float, instruments: Mapping[str, InstrumentRecord]
    ) -> None:
        rows = []
        markets = {}
        for pos in assets.positions:
            snapshot = _snapshot_price(pos, self.day)
            # 昨收和昨结只标记货值。让账本用持仓成本和柜台已含盈亏恢复基准。
            basis_price = snapshot.last_price if snapshot and snapshot.expires_at is None else None
            rows.append(snapshot_row(pos, self.day, basis_price))
            opening = day_opening(instruments.get(pos.symbol), self.day)
            cutoff = int(opening.timestamp() * 1000) if opening else 0
            markets[pos.symbol] = _Market(pos.extra["volume_multiple"], snapshot, cutoff)
        traded = _traded_volume(assets)
        if self._ledger is None:
            self._ledger = AccountLedger(assets.total_asset, rows, traded=traded)
        else:
            self._ledger.observe(assets.total_asset, rows, traded, missing)
        self._pending = _Source(
            assets.total_asset,
            assets.available_cash,
            datetime.fromisoformat(assets.update_time).astimezone(ZoneInfo("Asia/Shanghai")).isoformat(),
            assets.extra.get("trading_day") or self.day,
            native_number(assets.extra.get("static_balance")),
            markets,
        )
        self._adopt()

    def consume(self, instruments: Mapping[str, InstrumentRecord]) -> None:
        """只在监控线程处理本批事件，未对齐的快照不覆盖本地账。"""
        events = self.events
        if not events:
            return
        self._result = None
        for _ in range(len(events)):
            event = events.popleft()
            if isinstance(event, EquityObservation):
                self._observe(event.assets, event.missing, instruments)
            elif len(event) == 3:
                assert self._ledger is not None
                self._ledger.freeze(*event)
            elif not self._apply(event, instruments):
                self.events = None
                return

    @staticmethod
    def _resolve_multiple(row: _Market, instrument: InstrumentRecord | None) -> bool:
        if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
            return False
        multiple = native_number(getattr(instrument, "VolumeMultiple", None))
        if multiple and multiple > 0:
            row.multiple = multiple
        return True

    def _price(self, symbol: str, row: _Market, quote: Any, closed: bool, limit: float, fresh: bool) -> _Price | None:
        """只缓存同交易日的有效最新价。盘中继续严格要求新鲜行情。"""
        # 跨日参考价跟随已采纳的资产快照，修订可以同时间戳，不能与实时缓存比较新旧。
        snapshot = row.snapshot
        if not fresh and snapshot and snapshot.expires_at is not None:
            if closed and snapshot.timestamp <= limit < snapshot.expires_at:
                return snapshot
            snapshot = None
        last = self._last.get(symbol)
        if last and last.timestamp < row.opening:
            last = None
        if not fresh and snapshot and row.opening <= snapshot.timestamp <= limit:
            if not last or snapshot.timestamp > last.timestamp:
                self._last[symbol] = last = snapshot
        if fresh or (
            closed
            and quote is not None
            and valuation_quote_error(quote) is None
            and quote.extra.get("trading_day") == self.day
            and max(1, row.opening) <= quote.timestamp <= limit
            and (not last or quote.timestamp >= last.timestamp)
        ):
            if (
                not last
                or last.timestamp != quote.timestamp
                or last.last_price != quote.last_price
                or last.update_time != quote.update_time
            ):
                self._last[symbol] = last = _Price(quote.last_price, quote.timestamp, quote.update_time)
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
        source = self._source
        updates = self._updates
        for symbol, market in source.markets.items():
            if market.multiple is None and not self._resolve_multiple(market, instruments.get(symbol)):
                return {"status": "refresh"}
            state = session(symbol)
            valid_day = state != "expired" and source.day == self.day
            closed = state == "closed" and valid_day
            quote = quotes.get(symbol)
            fresh = ready and quote is not None and quote_error(quote) is None
            price = self._price(symbol, market, quote, closed, limit, fresh) if valid_day else None
            notional_only = price is not None and price.expires_at is not None
            inputs = (price.last_price if price else None, market.multiple, closed, valid_day, notional_only)
            if price is not market.price or inputs != market.sent:
                market.price = price
                market.sent = updates[symbol] = inputs
        if not updates and self._result is not None:
            return self._result
        return self._render(updates)

    def _render(self, updates: dict) -> dict[str, Any]:
        """只替换变更行，已交给监控线程的样本保持不变。"""
        assert self._ledger is not None
        equity, changes, expired, projected = self._ledger.mark_updates(updates)
        updates.clear()
        source = self._source
        for index, row in changes:
            position = _position(row, source.markets) if row[2][0] else None
            if index == len(self._rows):
                self._rows.append(position)
            else:
                self._rows[index] = position
        self._result = {
            "status": "ok",
            "base": source.base,
            "trading_day": source.day,
            "static_balance": source.static_balance if source.day == self.day and not expired else None,
            "available": source.available,
            "observed_at": source.observed_at,
            "equity": equity,
            "positions": [p for p in self._rows if p is not None],
            "projected": projected,
            "reconciling": self._ledger.reconciling,
            "expired": expired,
        }
        return self._result
