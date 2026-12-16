"""CTP 账户快照适配与监控行情选择。持仓和成交只在共享的 Rust 账本里维护。"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from datetime import date, datetime
from threading import Lock
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.algorithms.utils import clock_now
from axile.executor.ctp.quote_validation import valuation_quote_error
from axile.executor.ctp_product_sessions import ctp_valuation_session, get_ctp_product_sessions
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.position_attributes import native_number
from axile.executor.trading_calendar import TradingCalendar
from axile.server._native._simulation import AccountLedger, ConfirmedFills

_LONG = PositionDirection.LONG.value
_SHORT = PositionDirection.SHORT.value


def _snapshot_price(pos: Position, day: str) -> tuple | None:
    extra = pos.extra
    price = native_number(extra.get("last_price"))
    quote_day = extra.get("quote_trading_day")
    update_time = extra.get("quote_update_time")
    if not quote_day and update_time:
        quote_day = update_time[:10].replace("-", "")
    if price and price > 0 and quote_day == day:
        return price, extra.get("quote_timestamp") or 0, update_time
    return None


def _position(row: tuple, prices: dict[str, tuple]) -> dict:
    symbol, long, quantities, amounts, closed, valid = row
    volume, today, yesterday, frozen, available = quantities
    value, cost, average, daily, pnl = amounts
    quote = prices.get(symbol) if valid else None
    return {
        "symbol": symbol,
        "direction": _LONG if long else _SHORT,
        "volume": volume,
        "available_volume": available,
        "market_value": value,
        "price": quote[0] if quote else None,
        "quote_time": quote[2] if quote else None,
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

    observed_at: str
    day: str
    rows: list[dict | None] = field(default_factory=list)


class EquityBasis:
    """与执行共享一个账本，监控线程只做行情选择和展示转换。"""

    def __init__(self, ledger: AccountLedger):
        self._ledger = ledger
        self._basis_lock = Lock()
        self._source: _Source | None = None

    def observe_snapshot(
        self,
        assets: UnifiedAccountAssets,
        day: str,
        *,
        traded: float | None,
        confirmed: ConfirmedFills | None = None,
    ) -> bool:
        """同步柜台基准，行情信息随账本采纳的快照切换。"""
        rows = []
        snapshots = {}
        for pos in assets.positions:
            snapshot = _snapshot_price(pos, day)
            multiple = pos.extra["volume_multiple"]
            rows.append(pos.ledger_row(day=day, price=snapshot[0] if snapshot else None, unit=multiple))
            if snapshot:
                snapshots[pos.symbol] = snapshot
        source = _Source(
            datetime.fromisoformat(assets.update_time).astimezone(ZoneInfo("Asia/Shanghai")).isoformat(),
            assets.extra.get("trading_day") or day,
        )
        # 监控线程不能用上一份行情基准解释刚校准的账本。
        with self._basis_lock:
            if not self._ledger.sync(
                (assets.total_asset, assets.available_cash),
                rows,
                traded=traded,
                confirmed=confirmed,
                market=(day, snapshots, clock_now(tz=ZoneInfo("Asia/Shanghai")).timestamp() * 1000),
            ):
                return False
            self._source = source
        return True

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
            source = self._source
        if source is None:
            return {"status": "refresh"}

        now = clock_now(tz=ZoneInfo("Asia/Shanghai"))
        limit = now.timestamp() * 1000
        trading_day = date.fromisoformat(day)
        updates = {}

        def is_open(d: date) -> bool | None:
            return calendar.is_open(calendar_id, d)

        for symbol in set(ledger.symbols):
            instrument = instruments.get(symbol)
            if instrument and getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
                return {"status": "refresh"}
            multiple = native_number(getattr(instrument, "VolumeMultiple", None))
            sessions = get_ctp_product_sessions(
                getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", "")
            )
            state = ctp_valuation_session(sessions, now, trading_day, is_open)
            valid_day = state != "expired" and source.day == day
            closed = state == "closed" and valid_day
            quote = quotes.get(symbol)
            fresh = ready and quote is not None and quote_error(quote) is None
            candidate = None
            if quote is not None and (
                fresh or (closed and valuation_quote_error(quote) is None and quote.extra.get("trading_day") == day)
            ):
                candidate = (quote.last_price, quote.timestamp, quote.update_time)
            updates[symbol] = (multiple if multiple and multiple > 0 else None, candidate, closed, valid_day, fresh)
        result = ledger.estimate_ctp(revision, day, limit, updates)
        if result is None:
            return {"status": "quotes"}
        (equity, changes, expired, projected), prices, reconciling, base = result
        for index, row in changes:
            position = _position(row, prices) if row[2][0] else None
            if index == len(source.rows):
                source.rows.append(position)
            else:
                source.rows[index] = position
        output = {
            "status": "ok",
            "base": base,
            "available": cash[1],
            "observed_at": source.observed_at,
            "equity": equity,
            "positions": [p for p in source.rows if p is not None],
            "projected": projected or reconciling,
            "reconciling": reconciling,
            "expired": expired,
        }
        return output if ledger.revision == revision and ledger.valid else {"status": "quotes"}
