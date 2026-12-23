"""虚拟柜台行情，用户提供的函数在独立进程运行。"""

from collections.abc import Callable
from functools import partial
from multiprocessing.connection import Connection
from typing import cast

from axile.shared._native._trading import PriceData
from axile.shared.function_contract import accepts_context
from axile.shared.market_data import QUOTE_TIMEOUT
from axile.shared.portfolio_function import PortfolioFunctionError, _error_from_exception
from axile.shared.portfolio_runner import (
    run_portfolio_child,
)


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


def custom_quote_payload(code: str, symbols: list[str]) -> dict:
    """仅在用户选择自定义 Python 行情源时执行。"""
    from axile.shared.serialization import to_payload

    return {key: to_payload(row, mode="json") for key, row in read_custom_quotes(code, symbols).items()}


def test_custom_quotes(code: str, symbols: list[str]) -> dict:
    """编辑时和交易时共用隔离执行入口，编辑时允许部分标的没有行情。"""
    from axile.shared.adapter_input import AdapterError
    from axile.shared.error_details import exception_details

    try:
        return custom_quote_payload(code, symbols)
    except (ValueError, TimeoutError) as exc:
        raise AdapterError(422, detail=exception_details(exc, "行情测试失败")) from exc
