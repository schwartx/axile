"""股票与国内期货从同一账户账本按最新价展示估值，仅读取已有行情。"""

from collections.abc import Mapping
from ctypes import c_float
from datetime import datetime
from typing import Any

from axile.executor.account_orders import AccountOrderBook
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS, quote_time_error
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.position_attributes import native_number


def estimate_last(
    book: AccountOrderBook,
    quotes: Mapping[str, UnifiedPriceData | None],
    *,
    stock: bool = False,
    closed: bool = False,
) -> dict[str, Any]:
    """只用上一次柜台资产和此后逐笔记账的变化。缺价时保留快照价。"""
    ledger = book.ledger
    revision = ledger.revision
    basis = book.basis
    cash = ledger.cash
    if basis is None or cash is None or not ledger.valid:
        return {"status": "refresh"}
    now = clock_now().timestamp()
    observed = datetime.fromisoformat(basis.update_time).timestamp() * 1000
    prices = {}
    for pos in basis.positions:
        if stock:
            prices[pos.symbol] = pos.market_value / pos.volume if pos.market_value and pos.volume else None
        else:
            prices[pos.symbol] = pos.extra["market_value_provenance"]["price"]
    updates = {}
    times = {}
    for symbol in ledger.symbols:
        quote = quotes.get(symbol)
        price = prices.get(symbol)
        unit = None
        if (
            quote
            and quote.timestamp >= observed
            and (native_number(quote.last_price) or 0) > 0
            and (closed or not quote_time_error(quote.timestamp, now=now, max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS))
        ):
            # 掘金模拟使用单精度股票价格，快照市值保留柜台精度。
            price = c_float(quote.last_price).value if stock and price != quote.last_price else quote.last_price
            times[symbol] = quote.update_time
            unit = native_number(quote.extra.get("volume_multiple")) or None
        updates[symbol] = (price, unit, closed, True)
    if revision != ledger.revision:
        return {"status": "refresh"}
    equity, rows, expired, projected = ledger.mark_updates(updates)
    if revision != ledger.revision:
        return {"status": "refresh"}
    return {
        "status": "ok",
        **({"price_basis": "last"} if stock else {}),
        "base": basis.total_asset,
        "available": cash[1],
        "observed_at": basis.update_time,
        "equity": equity,
        "projected": projected,
        "expired": expired,
        "reconciling": ledger.reconciling or not ledger.settled,
        "positions": [_position(row, updates[row[0]][0], times.get(row[0]), stock) for _, row in rows if row[2][0] > 0],
    }


def _position(row: tuple, price: float | None, quote_time: str | None, stock: bool) -> dict:
    symbol, long, quantities, amounts, closed, _ = row
    qty, today, yesterday, frozen, available = quantities
    value, cost, average, profit, change = amounts
    return {
        "symbol": symbol,
        "direction": "多头" if long else "空头",
        "volume": qty,
        "available_volume": available,
        "market_value": value,
        "avg_price": average,
        "price": price,
        "quote_time": quote_time,
        "closed": closed,
        "pnl": change,
        "unrealized_pnl" if stock else "daily_holding_pnl": profit,
        "extra": {
            "position_attributes": {
                "today_volume": today,
                "yesterday_volume": yesterday,
                "position_price": average,
                "position_cost": cost,
                "frozen": frozen,
            }
        },
    }
