"""虚拟柜台行情，用户提供的函数在独立进程运行。"""

from collections.abc import Callable
from functools import partial
from multiprocessing.connection import Connection
from typing import cast

from axile.brokers import get_broker_plugin
from axile.brokers.market_data import MarketDataConfiguration
from axile.brokers.rebalance_signal import (
    SignalQuoteSource,
)
from axile.common.function_contract import accepts_context
from axile.server._native._trading import PriceData
from axile.server.market_data import QUOTE_TIMEOUT, read_configured_market_data
from axile.server.portfolio_function import PortfolioFunctionError, _error_from_exception
from axile.server.portfolio_runner import (
    run_portfolio_child,
)
from axile.server.tushare_quotes import read_tushare_quotes


def source_function(code: str, name: str) -> Callable[[object], object]:
    """加载用户配置的同步单参数函数。"""
    namespace: dict[str, object] = {}
    exec(compile(code, f"<{name}>", "exec"), namespace)  # noqa: S102 - 用户显式配置 Python 函数
    function = namespace.get(name)
    if not accepts_context(function):
        raise ValueError(f"请定义同步单参数函数 {name}")
    return cast(Callable[[object], object], function)


def _custom_quotes(
    fetch: Callable[[list[str]], object], symbols: list[str], *, allow_partial: bool = False
) -> dict[str, PriceData]:
    values = fetch(symbols)
    if not isinstance(values, dict):
        raise ValueError("行情函数必须返回按标的索引的字典")
    quotes: dict[str, PriceData] = {}
    for symbol in symbols:
        quote = values.get(symbol)
        if quote is None:
            if allow_partial:
                continue
            raise ValueError(f"缺少行情：{symbol}")
        if not isinstance(quote, PriceData):
            raise ValueError(f"行情函数必须返回 PriceData：{symbol}")
        quote.validate()
        quotes[symbol] = quote
    return quotes


def _read_broker_quotes(
    source: SignalQuoteSource,
    symbols: list[str],
    *,
    market_config: MarketDataConfiguration | None = None,
    starts: dict[str, int] | None = None,
) -> dict[str, PriceData]:
    if source.kind == "broker":
        fetch = get_broker_plugin(source.broker_type).signal_quotes
        assert fetch is not None
        return _custom_quotes(lambda codes: fetch(codes, market_config, starts or {}), symbols)
    if source.kind == "gm":
        return read_configured_market_data(("gm", source.gm_config()), symbols)
    if source.kind in ("ctp", "tq"):
        rows = read_configured_market_data((source.kind, market_config or source.futures_config()), symbols)
        if source.kind == "tq":
            from datetime import datetime

            from axile.brokers.schedule_clock import SCHEDULER_TIMEZONE
            from axile.common.trading_calendar import trading_day

            for key, quote in rows.items():
                local = datetime.fromtimestamp(quote.timestamp / 1000, SCHEDULER_TIMEZONE)
                rows[key] = quote.updated(trading_day=trading_day(local.replace(tzinfo=None)).strftime("%Y%m%d"))
        if source.kind == "ctp":
            from axile.executor.instrument_catalog_records import catalog_date, normalize_catalog_symbol
            from axile.server.account_runtime.catalog import get_catalog

            catalog = get_catalog()
            date = catalog_date()
            for key, quote in rows.items():
                if exchange := quote.exchange_id:
                    symbol = normalize_catalog_symbol(f"{exchange}.{quote.symbol}".upper())
                    if specs := catalog.cached_signal_specs(symbol, date):
                        rows[key] = quote.updated(volume_multiple=specs[0], price_tick=specs[1])
        return rows
    return read_tushare_quotes(source.url, source.token, symbols, QUOTE_TIMEOUT)


def _read_quote_test(code: str, symbols: list[str]) -> dict[str, PriceData]:
    return _custom_quotes(source_function(code, "fetch_quotes"), symbols, allow_partial=True)


def _run_test_child(pipe: Connection, read: Callable[[], object]) -> None:
    try:
        pipe.send(read())
    except BaseException as error:  # noqa: BLE001 - 子进程负责回传用户函数错误
        pipe.send(error if isinstance(error, PortfolioFunctionError) else _error_from_exception(error))
    finally:
        pipe.close()


def read_custom_quotes(code: str, symbols: list[str]) -> dict[str, PriceData]:
    """行情测试与实际取价共用进程隔离和超时回收。"""
    read = partial(_read_quote_test, code, symbols)
    try:
        return cast(dict[str, PriceData], run_portfolio_child(_run_test_child, (read,), QUOTE_TIMEOUT))
    except TimeoutError as error:
        raise TimeoutError("自定义行情查询超时") from error
    except (EOFError, BrokenPipeError) as error:
        raise ValueError("调仓信号计算进程异常退出") from error
