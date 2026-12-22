"""独立行情草稿测试。"""

from contextlib import closing

from axile.brokers.local.quotes import _read_broker_quotes, _read_quote_test
from axile.brokers.local.sources import signal_market_config
from axile.brokers.market_data import MarketDataUnavailable
from axile.brokers.rebalance_signal import SignalQuoteSource
from axile.shared.adapter_input import AdapterError, parse_body
from axile.shared.error_details import exception_details
from axile.shared.market_data import QUOTE_TIMEOUT
from axile.shared.portfolio_function import _error_from_exception
from axile.shared.tushare_quotes import read_tushare_quotes


async def test_signal_quotes(source: dict, symbols: list[str], follow_account_id: int | None, *, standalone: bool):
    """只在一次性账户进程内直接运行用户草稿，超时由主管回收。"""
    config = parse_body(SignalQuoteSource, source)
    try:
        market = await signal_market_config(config, follow_account_id)
        return _test_quotes(config, symbols, market, standalone)
    except (ValueError, TimeoutError, MarketDataUnavailable) as exc:
        raise AdapterError(422, detail=exception_details(exc, "行情测试失败")) from exc


def _test_quotes(source, symbols, market_config, standalone):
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
        if not standalone:
            raise ValueError("自定义行情测试必须在独立进程运行")
        try:
            quotes = _read_quote_test(source.code, symbols)
        except BaseException as exc:
            raise _error_from_exception(exc) from exc
        missing = "行情函数未返回该标的行情"
    return {
        "missing": missing,
        "quotes": {
            symbol: {
                "last_price": quote.last_price,
                "timestamp": quote.timestamp,
                "bids": quote.bids,
                "asks": quote.asks,
            }
            for symbol, quote in quotes.items()
            if symbol in symbols
        },
    }
