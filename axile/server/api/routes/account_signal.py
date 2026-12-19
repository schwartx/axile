"""调仓信号测试与发布。"""

import asyncio
from contextlib import closing
from dataclasses import dataclass
from typing import Annotated, Any

from fastapi import APIRouter, Depends, HTTPException
from msgspec import Meta

from axile.channels.market_data import MarketDataConfiguration, MarketDataUnavailable
from axile.channels.rebalance_signal import (
    SignalQuoteSource,
)
from axile.common.gm_symbols import GM_SYMBOL_RESOLVER
from axile.executor.local.quotes import _read_channel_quotes, run_signal_quote_test
from axile.executor.local.sources import signal_market_config
from axile.server._native._trading import PriceData
from axile.server.api.inputs import json_body
from axile.server.error_details import exception_details
from axile.server.tushare_quotes import read_tushare_quotes

router = APIRouter()
QUOTE_TEST_TIMEOUT = 5


@dataclass(kw_only=True)
class SignalQuoteTestRequest:
    """用当前行情来源的草稿测试一组标的。"""

    quote_source: SignalQuoteSource
    follow_account_id: int | None = None
    symbols: Annotated[list[Annotated[str, Meta(min_length=1, max_length=80)]], Meta(min_length=1, max_length=10)]

    __forbid_unknown__ = True


def _read_gm_test_quotes(source: SignalQuoteSource, symbols: list[str], errors: dict[str, str]) -> dict[str, PriceData]:
    for symbol in symbols:
        try:
            GM_SYMBOL_RESOLVER.to_gm(symbol)
        except ValueError as exc:
            errors[symbol] = str(exc)
    valid = [symbol for symbol in symbols if symbol not in errors]
    if valid:
        with closing(source.gm_config().open()) as market:
            try:
                return market.snapshot(valid, timeout=QUOTE_TEST_TIMEOUT, allow_partial=True)
            except (TimeoutError, MarketDataUnavailable) as exc:
                errors.update({symbol: str(exc) for symbol in valid})
    return {}


def _test_quotes(
    payload: SignalQuoteTestRequest, market_config: MarketDataConfiguration | None = None
) -> dict[str, Any]:
    source = payload.quote_source
    if source.kind in ("gm", "tushare"):
        symbols = list(dict.fromkeys(symbol.strip().upper() for symbol in payload.symbols))
    else:
        symbols = list(dict.fromkeys(symbol.strip() for symbol in payload.symbols))
    errors: dict[str, str] = {}
    if source.kind == "gm":
        quotes = _read_gm_test_quotes(source, symbols, errors)
        missing = "掘金未返回该标的行情"
    elif source.kind == "tushare":
        quotes = read_tushare_quotes(source.url, source.token, symbols, QUOTE_TEST_TIMEOUT, allow_partial=True)
        missing = "Tushare 未返回该标的行情"
    elif source.kind in ("ctp", "tq"):
        with closing((market_config or source.futures_config()).open()) as market:
            quotes = market.snapshot(symbols, timeout=QUOTE_TEST_TIMEOUT)
        missing = "未返回该合约行情"
    elif source.kind == "channel":
        quotes = _read_channel_quotes(source, symbols, QUOTE_TEST_TIMEOUT, market_config=market_config)
        missing = "渠道未返回该标的行情"
    else:
        quotes = run_signal_quote_test(source.code, symbols, QUOTE_TEST_TIMEOUT)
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
                "error": None if quote is not None else errors.get(symbol, missing),
            }
            for symbol in symbols
        ],
    }


@router.post("/signal/quote-test", response_model=None)
async def test_signal_quotes(
    payload: Annotated[SignalQuoteTestRequest, Depends(json_body(SignalQuoteTestRequest))],
) -> dict[str, Any]:
    """用当前草稿查询一次行情。"""
    try:
        market_config = await signal_market_config(payload.quote_source, payload.follow_account_id)
        return await asyncio.to_thread(_test_quotes, payload, market_config)
    except (ValueError, TimeoutError, MarketDataUnavailable) as exc:
        raise HTTPException(422, detail=exception_details(exc, "行情测试失败")) from exc
