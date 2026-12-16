"""CTP 账户快照适配与监控行情选择。持仓和成交只在共享的 Rust 账本里维护。"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass
from datetime import date, datetime
from threading import Lock
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import ConfirmedFill
from axile.executor.algorithms.utils import clock_now
from axile.executor.ctp.accounting import turnover
from axile.executor.ctp.quote_validation import valuation_quote_error
from axile.executor.ctp_product_sessions import ctp_valuation_session, get_ctp_product_sessions
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.position_attributes import native_number
from axile.executor.trading_calendar import TradingCalendar
from axile.server._native._simulation import AccountLedger

_LONG = PositionDirection.LONG.value
_SHORT = PositionDirection.SHORT.value


@dataclass(slots=True)
class _Price:
    last_price: float
    timestamp: int
    update_time: str | None


@dataclass(slots=True)
class _Market:
    multiple: float | None = None
    snapshot: _Price | None = None
    price: _Price | None = None
    sent: tuple | None = None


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


@dataclass(slots=True)
class _Source:
    """基准观测时间和展示行情，不保存另一份持仓。"""

    base: float
    observed_at: str
    day: str
    markets: dict[str, _Market]


class EquityBasis:
    """与执行共享一个账本，监控线程只做行情选择和展示转换。"""

    def __init__(self, ledger: AccountLedger):
        self._ledger = ledger
        self._basis_lock = Lock()
        self._last: dict[str, _Price] = {}
        self._source: _Source | None = None
        self._pending: _Source | None = None
        self._rows: list[dict | None] = []
        self._revision = -1
        self._result: dict[str, Any] | None = None

    def observe_snapshot(
        self,
        assets: UnifiedAccountAssets,
        day: str,
        execution: str | None = None,
        *,
        confirmed: list[ConfirmedFill] | None = None,
    ) -> bool:
        """同步柜台基准，行情信息随账本采纳的快照切换。"""
        rows = []
        markets = {}
        for pos in assets.positions:
            snapshot = _snapshot_price(pos, day)
            multiple = pos.extra["volume_multiple"]
            rows.append(pos.ledger_row(day=day, price=snapshot.last_price if snapshot else None, unit=multiple))
            markets[pos.symbol] = _Market(multiple, snapshot)
        source = _Source(
            assets.total_asset,
            datetime.fromisoformat(assets.update_time).astimezone(ZoneInfo("Asia/Shanghai")).isoformat(),
            assets.extra.get("trading_day") or day,
            markets,
        )
        totals = turnover(assets)
        traded = sum(qty for qty, _ in totals.values()) if totals is not None else None
        # 监控线程不能用上一份行情基准解释刚校准的账本。
        with self._basis_lock:
            if not self._ledger.sync(
                (assets.total_asset, assets.available_cash),
                rows,
                traded=traded,
                execution=execution,
                confirmed=confirmed,
            ):
                return False
            self._pending = source
        return True

    @staticmethod
    def _resolve_multiple(row: _Market, instrument: InstrumentRecord | None) -> bool:
        if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
            return False
        multiple = native_number(getattr(instrument, "VolumeMultiple", None))
        if multiple and multiple > 0:
            row.multiple = multiple
        return True

    def _price(
        self, symbol: str, row: _Market, quote: Any, closed: bool, limit: float, fresh: bool, day: str
    ) -> _Price | None:
        """只缓存同交易日的有效最新价。盘中继续严格要求新鲜行情。"""
        last = self._last.get(symbol)
        if (
            not fresh
            and row.snapshot
            and row.snapshot.timestamp <= limit
            and (not last or row.snapshot.timestamp > last.timestamp)
        ):
            self._last[symbol] = last = row.snapshot
        if fresh or (
            closed
            and quote is not None
            and valuation_quote_error(quote) is None
            and quote.extra.get("trading_day") == day
            and 0 < quote.timestamp <= limit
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

    def _refresh_symbols(self, source: _Source, revision: int) -> None:
        if revision != self._revision:
            for symbol in self._ledger.symbols:
                source.markets.setdefault(symbol, _Market())
            self._result = None
            self._revision = revision

    def estimate(
        self,
        subscribed: bool,
        day: str,
        instruments: Mapping[str, InstrumentRecord],
        quotes: dict,
        quote_error: Callable,
        ready: bool,
        calendar: TradingCalendar,
        calendar_id: str,
    ) -> dict[str, Any] | None:
        """只在订阅时按变化行情估值。"""
        if not subscribed:
            return None
        ledger = self._ledger
        with self._basis_lock:
            revision = ledger.revision
            cash = ledger.cash
            if cash is None or not ledger.valid:
                return {"status": "refresh"}
            if self._pending is not None and not ledger.waiting:
                if not ledger.reconciling:
                    self._source = self._pending
                    self._rows.clear()
                self._pending = None
            source = self._source
        if source is None:
            return {"status": "refresh"}
        self._refresh_symbols(source, revision)

        now = clock_now(tz=ZoneInfo("Asia/Shanghai"))
        limit = now.timestamp() * 1000
        trading_day = date.fromisoformat(day)
        updates = {}

        def is_open(d: date) -> bool | None:
            return calendar.is_open(calendar_id, d)

        for symbol, market in source.markets.items():
            if market.multiple is None and not self._resolve_multiple(market, instruments.get(symbol)):
                return {"status": "refresh"}
            instrument = instruments.get(symbol)
            sessions = get_ctp_product_sessions(
                getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", "")
            )
            state = ctp_valuation_session(sessions, now, trading_day, is_open)
            valid_day = state != "expired" and source.day == day
            closed = state == "closed" and valid_day
            quote = quotes.get(symbol)
            fresh = ready and quote is not None and quote_error(quote) is None
            price = self._price(symbol, market, quote, closed, limit, fresh, day) if valid_day else None
            inputs = (price.last_price if price else None, market.multiple, closed, valid_day)
            if price is not market.price or inputs != market.sent:
                market.price = price
                market.sent = updates[symbol] = inputs
        if ledger.revision != revision:
            for symbol in updates:
                source.markets[symbol].sent = None
            return {"status": "quotes"}
        if not updates and self._result is not None:
            return self._result
        equity, changes, expired, projected = ledger.mark_updates(updates)
        for index, row in changes:
            source.markets.setdefault(row[0], _Market())
            position = _position(row, source.markets) if row[2][0] else None
            if index == len(self._rows):
                self._rows.append(position)
            else:
                self._rows[index] = position
        reconciling = ledger.reconciling or not ledger.settled
        self._result = {
            "status": "ok",
            "base": source.base,
            "available": cash[1],
            "observed_at": source.observed_at,
            "equity": equity,
            "positions": [p for p in self._rows if p is not None],
            "projected": projected or reconciling,
            "reconciling": reconciling,
            "expired": expired,
        }
        return self._result if ledger.revision == revision and ledger.valid else {"status": "quotes"}
