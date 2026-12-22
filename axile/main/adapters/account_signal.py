"""独立行情草稿测试。"""

import asyncio
from contextlib import closing
from dataclasses import dataclass
from typing import Annotated, Any

from msgspec import Meta

from axile.brokers.local.quotes import _read_broker_quotes, read_custom_quotes
from axile.brokers.local.sources import signal_market_config
from axile.brokers.market_data import MarketDataConfiguration, MarketDataUnavailable
from axile.brokers.rebalance_signal import (
    SignalAccountConfig,
    SignalQuoteSource,
)
from axile.main.adapters import AdapterError, parse_body
from axile.shared.error_details import exception_details
from axile.shared.market_data import QUOTE_TIMEOUT
from axile.shared.serialization import parse_input, to_payload
from axile.shared.tushare_quotes import read_tushare_quotes


@dataclass(kw_only=True)
class SignalQuoteTestRequest:
    """用当前行情来源的草稿测试一组标的。"""

    quote_source: SignalQuoteSource
    follow_account_id: int | None = None
    symbols: Annotated[list[Annotated[str, Meta(min_length=1, max_length=80)]], Meta(min_length=1, max_length=10)]

    __forbid_unknown__ = True


def _test_quotes(
    payload: SignalQuoteTestRequest, market_config: MarketDataConfiguration | None = None
) -> dict[str, Any]:
    source = payload.quote_source
    symbols = list(dict.fromkeys(payload.symbols))
    if source.kind == "gm":
        with closing(source.gm_config().open()) as market:
            try:
                quotes = market.snapshot(symbols, timeout=QUOTE_TIMEOUT, allow_partial=True)
            except (TimeoutError, MarketDataUnavailable) as exc:
                quotes = {}
                missing = str(exc)
            else:
                missing = "掘金未返回该标的行情"
    elif source.kind == "tushare":
        quotes = read_tushare_quotes(source.url, source.token, symbols, QUOTE_TIMEOUT, allow_partial=True)
        missing = "Tushare 未返回该标的行情"
    elif source.kind in ("ctp", "tq"):
        with closing((market_config or source.futures_config()).open()) as market:
            quotes = market.snapshot(symbols, timeout=QUOTE_TIMEOUT)
        missing = "未返回该合约行情"
    elif source.kind == "broker":
        quotes = _read_broker_quotes(source, symbols, market_config=market_config)
        missing = "交易接口未返回该标的行情"
    else:
        quotes = read_custom_quotes(source.code, symbols)
        missing = "行情函数未返回该标的行情"
    return {
        "items": [
            {
                "symbol": symbol,
                "quote": {
                    "last_price": quote.last_price,
                    "timestamp": quote.timestamp,
                    "bids": quote.bids,
                    "asks": quote.asks,
                }
                if (quote := quotes.get(symbol)) is not None
                else None,
                "error": None if quote is not None else missing,
            }
            for symbol in symbols
        ],
    }


async def test_signal_quotes(request: dict) -> dict[str, Any]:
    """用当前草稿查询一次行情。"""
    payload = parse_body(SignalQuoteTestRequest, request)
    try:
        market_config = await signal_market_config(payload.quote_source, payload.follow_account_id)
        return await asyncio.to_thread(_test_quotes, payload, market_config)
    except (ValueError, TimeoutError, MarketDataUnavailable) as exc:
        raise AdapterError(422, detail=exception_details(exc, "行情测试失败")) from exc


def signal_config(config: dict) -> dict:
    """按插件定义返回编辑页需要的行情与期初持仓字段。"""
    account = parse_input(SignalAccountConfig, config)
    return {"account_config": to_payload(account, mode="json", exclude={"broker_type"})}
