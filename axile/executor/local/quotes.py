"""用独立进程执行调仓信号的只读数据函数与组合。"""

from collections.abc import Callable
from functools import partial
from multiprocessing.connection import Connection
from typing import cast

from axile.channels import get_channel
from axile.channels.market_data import MarketDataConfiguration
from axile.channels.rebalance_signal import (
    SignalQuoteSource,
)
from axile.common.function_contract import accepts_context
from axile.server._native._trading import PriceData
from axile.server.market_data import read_configured_market_data
from axile.server.portfolio_function import PortfolioFunctionError, _error_from_exception
from axile.server.portfolio_runner import (
    ContractReader,
    QuoteReader,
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


def _read_channel_quotes(
    source: SignalQuoteSource,
    symbols: list[str],
    timeout: float,
    *,
    market_config: MarketDataConfiguration | None = None,
    starts: dict[str, int] | None = None,
) -> dict[str, PriceData]:
    if source.kind == "channel":
        fetch = get_channel(source.channel).signal_quotes
        assert fetch is not None
        return _custom_quotes(lambda codes: fetch(codes, market_config, starts or {}), symbols)
    if source.kind == "gm":
        return read_configured_market_data(("gm", source.gm_config()), symbols, timeout=timeout)
    if source.kind in ("ctp", "tq"):
        rows = read_configured_market_data(
            (source.kind, market_config or source.futures_config()), symbols, timeout=timeout
        )
        if source.kind == "tq":
            from datetime import datetime
            from zoneinfo import ZoneInfo

            from shinny_calendar import CalendarUtility

            SCHEDULER_TIMEZONE = ZoneInfo("Asia/Shanghai")

            calendar = CalendarUtility()
            for key, quote in rows.items():
                local = datetime.fromtimestamp(quote.timestamp / 1000, SCHEDULER_TIMEZONE)
                rows[key] = quote.updated(
                    trading_day=calendar.trading_day(local.replace(tzinfo=None)).strftime("%Y%m%d")
                )
        if source.kind == "ctp":
            from axile.server.account_runtime.catalog import get_catalog

            catalog = get_catalog()
            for key, quote in rows.items():
                if (
                    (exchange := quote.exchange_id)
                    and (instrument := catalog.cached_signal_specs(f"{exchange}.{quote.symbol}"))
                    and instrument.has_specs
                ):
                    rows[key] = quote.updated(volume_multiple=instrument.multiplier, price_tick=instrument.tick)
        return rows
    return read_tushare_quotes(source.url, source.token, symbols, timeout)


def _read_quote_test(code: str, symbols: list[str]) -> dict[str, PriceData]:
    return _custom_quotes(source_function(code, "fetch_quotes"), symbols, allow_partial=True)


def _run_test_child(pipe: Connection, read: Callable[[], object]) -> None:
    try:
        pipe.send(read())
    except BaseException as error:  # noqa: BLE001 - 子进程负责回传用户函数错误
        pipe.send(error if isinstance(error, PortfolioFunctionError) else _error_from_exception(error))
    finally:
        pipe.close()


def run_signal_quote_test(code: str, symbols: list[str], timeout: float) -> dict[str, PriceData]:
    """单独执行行情草稿，沿用信号计算的进程隔离和超时回收。"""
    read = partial(_read_quote_test, code, symbols)
    return cast(dict[str, PriceData], _run_isolated_signal(_run_test_child, (read,), timeout))


def _run_isolated_signal(
    target: Callable[..., None],
    args: tuple[object, ...],
    timeout: float,
    read_quotes: QuoteReader | None = None,
    *,
    read_contracts: ContractReader | None = None,
    output: dict[str, str] | None = None,
) -> object:
    try:
        return run_portfolio_child(target, args, timeout, read_quotes, read_contracts=read_contracts, output=output)
    except TimeoutError as error:
        raise TimeoutError("调仓信号取数或计算超时") from error
    except (EOFError, BrokenPipeError) as error:
        raise ValueError("调仓信号计算进程异常退出") from error
