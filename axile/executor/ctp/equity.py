"""CTP 账户快照适配与监控行情选择。持仓和成交只在共享的 Rust 账本里维护。"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from datetime import date, datetime
from typing import Any
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.executor.account_orders import ConfirmedFill, LedgerAdapter
from axile.executor.algorithms.utils import clock_now
from axile.executor.ctp.quote_validation import valuation_quote_error
from axile.executor.ctp_product_sessions import ctp_valuation_session, get_ctp_product_sessions
from axile.executor.instrument_catalog_records import InstrumentRecord
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.position_attributes import native_number
from axile.executor.trading_calendar import TradingCalendar
from axile.server._native._simulation import Turnover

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


class EquityBasis:
    """根据交易时段准备行情输入，采纳和估值均由常驻账本完成。"""

    def __init__(self, book: LedgerAdapter):
        self._book = book

    def observe_snapshot(
        self,
        assets: UnifiedAccountAssets,
        day: str,
        *,
        totals: Turnover | None,
        confirmed: list[ConfirmedFill] | None = None,
        execution: str | None = None,
        revision: int | None = None,
    ) -> UnifiedAccountAssets:
        """在同一个版本安装资金、持仓、逐笔及行情基准。"""
        rows = []
        snapshots = {}
        for pos in assets.positions:
            snapshot = _snapshot_price(pos, day)
            multiple = pos.extra["volume_multiple"]
            rows.append(pos.ledger_row(day=day, price=snapshot[0] if snapshot else None, unit=multiple))
            if snapshot:
                snapshots[pos.symbol] = snapshot
        observed_day = assets.extra.get("trading_day") or day
        limit = clock_now(tz=ZoneInfo("Asia/Shanghai")).timestamp() * 1000
        return self._book.remember_assets(
            assets,
            execution,
            revision=revision,
            rows=rows,
            confirmed=confirmed,
            ctp=(totals, observed_day, snapshots, limit),
        )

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
        ledger = self._book.ledger
        revision = ledger.revision
        if not ledger.valid or not ledger.has_basis:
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
            valid_day = state != "expired"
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
        (equity, rows, expired, projected), prices, reconciling, (base, available, observed) = result
        output = {
            "status": "ok",
            "base": base,
            "available": available,
            "observed_at": datetime.fromisoformat(observed).astimezone(ZoneInfo("Asia/Shanghai")).isoformat(),
            "equity": equity,
            "positions": [_position(row, prices) for _, row in rows],
            "projected": projected or reconciling,
            "reconciling": reconciling,
            "expired": expired,
        }
        return output if ledger.revision == revision and ledger.valid else {"status": "quotes"}
