"""虚拟柜台行情，用户提供的函数在独立进程运行。"""

import asyncio
import inspect
from collections.abc import Callable
from multiprocessing import get_context
from multiprocessing.connection import Connection
from threading import Event, Thread
from typing import cast

from axile.portfolio.function import PortfolioFunctionError, _error_from_exception
from axile.portfolio.runner import run_portfolio_child, send_result
from axile.shared._native._trading import PriceData
from axile.shared.market_data import QUOTE_TIMEOUT
from axile.shared.python_exception import record_exception
from axile.trace import bind as bind_trace, child_identity, enter_child

trace = bind_trace(__file__)


def _script(code: str) -> dict:
    namespace: dict = {}
    exec(compile(code, "<subscribe>", "exec"), namespace)  # noqa: S102
    subscribe = namespace.get("subscribe")
    if not inspect.iscoroutinefunction(subscribe):
        raise ValueError("请定义 async def subscribe(symbols, on_quote)")
    params = list(inspect.signature(subscribe).parameters.values())
    if len(params) != 2 or any(p.kind not in (p.POSITIONAL_ONLY, p.POSITIONAL_OR_KEYWORD) for p in params):
        raise ValueError("subscribe 必须接收 symbols 和 on_quote 两个位置参数")
    return namespace


def _validated(symbols: list[str], emit: Callable):
    requested = set(symbols)

    def on_quote(quote: PriceData) -> None:
        if not isinstance(quote, PriceData) or quote.symbol not in requested:
            raise ValueError("on_quote 只接受已订阅标的的 PriceData")
        quote.validate()
        emit(quote)

    return on_quote


async def _first(subscribe: Callable, symbols: list[str]) -> dict[str, PriceData]:
    quotes: dict[str, PriceData] = {}
    ready = asyncio.Event()

    def receive(quote: PriceData) -> None:
        quotes[quote.symbol] = quote
        if len(quotes) == len(set(symbols)):
            ready.set()

    async with asyncio.TaskGroup() as group:
        task = group.create_task(subscribe(symbols, _validated(symbols, receive)))
        task.add_done_callback(lambda _: ready.set())
        await ready.wait()
        task.cancel()
    return quotes


def _stream_child(pipe: Connection, source: dict, symbols: list[str], identity) -> None:
    with enter_child(identity):
        try:
            emit = _validated(symbols, pipe.send)
            if source["kind"] == "custom":
                asyncio.run(_script(source["code"])["subscribe"](symbols, emit))
            elif source["kind"] == "tq":
                from axile.brokers.tq.market_data import subscribe

                subscribe(source, symbols, emit)
            else:
                from axile.brokers.gm.quote_stream import subscribe

                subscribe(source, symbols, emit)
        except Exception as error:
            record_exception(error, source.get("code", ""), "<subscribe>")
            pipe.send(str(error))
        finally:
            pipe.close()


def subscribe_quotes(source: dict, symbols: list[str], sink: Callable) -> Callable[[], None]:
    """一份订阅对应一个隔离进程。换订或账户关闭时同步停止旧进程。"""
    context = get_context("spawn")
    reader, writer = context.Pipe(duplex=False)
    process = context.Process(target=_stream_child, args=(writer, source, symbols, child_identity()), daemon=True)
    stopped = Event()

    def receive() -> None:
        try:
            while not stopped.is_set():
                row = reader.recv()
                if isinstance(row, str):
                    trace(row)
                    break
                if not stopped.is_set():
                    sink(row)
        except (EOFError, OSError):
            pass
        finally:
            reader.close()
            if not stopped.wait(1):
                sink(None)

    thread = Thread(target=receive, daemon=True)
    try:
        process.start()
        thread.start()
    finally:
        writer.close()

    def close() -> None:
        stopped.set()
        if process.is_alive():
            process.terminate()
        process.join(1)
        if process.is_alive():
            process.kill()
            process.join()
        thread.join()
        process.close()

    return close


def _read_quote_test(code: str, symbols: list[str], starts: dict[str, int] | None) -> dict[str, PriceData]:
    namespace = _script(code)
    quotes = asyncio.run(_first(namespace["subscribe"], symbols))
    history = namespace.get("fetch_follow_events")
    if history is not None and starts:
        for symbol, quote in quotes.items():
            start = starts.get(symbol)
            if start and start < quote.timestamp and quote.follow_events is None:
                events = history(symbol, start, quote.timestamp)
                quotes[symbol] = PriceData(**{**quote._snapshot(), "follow_events": events})
    return quotes


def _run_test_child(pipe: Connection, code: str, symbols: list[str], starts: dict[str, int] | None) -> None:
    try:
        send_result(pipe, _read_quote_test(code, symbols, starts))
    except BaseException as error:  # noqa: BLE001 - 子进程负责回传用户函数错误
        record_exception(error, code, "<subscribe>")
        if not isinstance(error, PortfolioFunctionError):
            error = _error_from_exception(error, "<subscribe>")
        send_result(pipe, error)
    finally:
        pipe.close()


def read_custom_quotes(code: str, symbols: list[str], starts: dict[str, int] | None = None) -> dict[str, PriceData]:
    """行情测试与实际取价共用进程隔离和超时回收。"""
    try:
        quotes = cast(
            dict[str, PriceData], run_portfolio_child(_run_test_child, (code, symbols, starts), QUOTE_TIMEOUT)
        )
        # @trace 行情函数已返回
        trace(len(symbols), len(quotes))
        return quotes
    except TimeoutError as error:
        # @trace 行情函数超时
        trace(QUOTE_TIMEOUT)
        raise TimeoutError("自定义行情查询超时") from error
    except (EOFError, BrokenPipeError) as error:
        raise ValueError("行情函数进程异常退出") from error


def custom_quote_payload(code: str, symbols: list[str], starts: dict[str, int] | None = None) -> dict:
    """仅在用户选择自定义 Python 行情源时执行。"""
    from axile.shared.serialization import to_payload

    quotes = read_custom_quotes(code, symbols, starts)
    return {key: to_payload(row, mode="json") for key, row in quotes.items()}


def test_custom_quotes(code: str, symbols: list[str]) -> dict:
    """编辑时和交易时共用隔离执行入口，编辑时允许部分标的没有行情。"""
    from axile.main.adapters.input import AdapterError
    from axile.shared.error_details import exception_details

    try:
        return custom_quote_payload(code, symbols)
    except (ValueError, TimeoutError) as exc:
        raise AdapterError(422, detail=exception_details(exc, "行情测试失败")) from exc
