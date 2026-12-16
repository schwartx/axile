"""股票与国内期货从同一账户账本按最新价展示估值，仅读取已有行情。"""

from collections.abc import Mapping
from datetime import datetime
from typing import Any

from axile.executor.account_orders import LedgerAdapter
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.market_data_validation import DEFAULT_QUOTE_MAX_AGE_SECONDS, quote_time_error
from axile.executor.models.unified_price import UnifiedPriceData
from axile.executor.position_attributes import native_number


def estimate_last(
    book: LedgerAdapter,
    quotes: Mapping[str, UnifiedPriceData | None],
    *,
    stock: bool = False,
    closed: bool = False,
) -> dict[str, Any]:
    """只用上一次柜台资产和此后逐笔记账的变化。缺价时保留快照价。"""
    ledger = book.ledger
    revision = ledger.revision
    observed_at = ledger.observed_at
    if not observed_at:
        return {"status": "refresh"}
    observed = datetime.fromisoformat(observed_at).timestamp() * 1000
    now = clock_now().timestamp()
    inputs = {}
    for symbol in ledger.symbols:
        quote = quotes.get(symbol)
        if (
            quote
            and quote.timestamp >= observed
            and (native_number(quote.last_price) or 0) > 0
            and (closed or not quote_time_error(quote.timestamp, now=now, max_age=DEFAULT_QUOTE_MAX_AGE_SECONDS))
        ):
            inputs[symbol] = (
                quote.last_price,
                native_number(quote.extra.get("volume_multiple")) or None,
                quote.update_time,
            )
    if revision != ledger.revision:
        return {"status": "refresh"}
    result = ledger.estimate_last(stock, closed, inputs)
    if result is None or revision != ledger.revision:
        return {"status": "refresh"}
    base, observed_at, available, selected, (equity, rows, expired, projected), reconciling = result
    return {
        "status": "ok",
        **({"price_basis": "last"} if stock else {}),
        "base": base,
        "available": available,
        "observed_at": observed_at,
        "equity": equity,
        "projected": projected,
        "expired": expired,
        "reconciling": reconciling,
        "positions": [_position(row, *selected[row[0]], stock) for _, row in rows if row[2][0] > 0],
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
