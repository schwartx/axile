"""账户组合计算、独立组合试跑与信号数据函数。"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from multiprocessing import get_context
from multiprocessing.connection import Connection
from typing import TYPE_CHECKING, cast

from axile.algorithms.utils.clock import clock_monotonic
from axile.portfolio.context import Context, ContextSettings
from axile.portfolio.errors import catalog_code
from axile.portfolio.function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)
from axile.portfolio.simulation import SimulationAccount
from axile.portfolio.target import PortfolioTarget
from axile.shared._native import _trading
from axile.shared.market_data import MarketDataUnavailable
from axile.shared.python_output import capture_python_output

if TYPE_CHECKING:
    from multiprocessing.process import BaseProcess

    from axile.shared._native._core import StrategyAccount

from axile.trace import bind as bind_trace
from axile.trace import child_gap, child_identity, enter_child, inherit_gap

trace = bind_trace(__file__)

PORTFOLIO_FUNCTION_TIMEOUT_SECONDS = 30.0
"""手动试算、刷新或预览共用的时间上限。"""

PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS = 5.0
"""子进程返回结果和退出的通信余量."""

PORTFOLIO_RPC_TIMEOUT = PORTFOLIO_FUNCTION_TIMEOUT_SECONDS + PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS


type QuoteReader = Callable[[list[str]], dict[str, _trading.PriceData]]
QUERY_BATCH_SIZE = 50


@dataclass(frozen=True, slots=True)
class _QuoteRequest:
    symbols: list[str]


@dataclass(frozen=True, slots=True)
class _PartialReply:
    payload: object


def send_result(pipe: Connection, payload: object) -> None:
    """子进程仅在采集缺失时附加标志，不修改函数结果和取价请求。"""
    pipe.send(_PartialReply(payload) if child_gap() else payload)


def _run_sample_portfolio_child(
    connection: Connection,
    code: str,
    settings: ContextSettings,
    simulation_account: SimulationAccount | None,
    read_market: bool,
    capture_output: bool,
    cache_prefix: str | None = None,
) -> None:
    """在子进程内构造独立账户快照并返回函数结果载荷。"""
    output: dict[str, str] | None = {} if capture_output else None
    payload: object
    try:
        if simulation_account is not None:
            quotes = {q.symbol: q for q in simulation_account.quotes}

            def simulated(symbols):
                missing = [symbol for symbol in symbols if symbol not in quotes]
                if missing:
                    raise ValueError(f"缺少模拟行情: {', '.join(missing)}")
                return {symbol: quotes[symbol] for symbol in symbols}

            context = Context(settings=settings, simulation=simulation_account.account, read_quotes=simulated)
        elif read_market:

            def market(symbols):
                connection.send(_QuoteRequest(symbols))
                result = connection.recv()
                if isinstance(result, Exception):
                    raise result
                return result

            context = Context(settings=settings, read_quotes=market)
        else:
            context = Context(settings=settings)
        with capture_python_output(output):
            payload = calculate_portfolio_target(code, context, cache_prefix=cache_prefix, output=output, trial=True)
    except BaseException as exc:  # noqa: BLE001 - 子进程边界统一回传结构化错误
        payload = exc if isinstance(exc, PortfolioFunctionError) else _error_from_exception(exc)
    try:
        send_result(connection, (payload, output) if capture_output else payload)
    finally:
        connection.close()


def _stop_process(process: BaseProcess) -> None:
    """终止并回收仍在运行的试跑进程。"""
    if process.is_alive():
        process.terminate()
        process.join(timeout=2.0)
    if process.is_alive():
        process.kill()
        process.join(timeout=2.0)


def calculate_sample_portfolio(
    code: str,
    simulation_account: SimulationAccount,
    output: dict[str, str],
    *,
    cache_prefix: str | None = None,
) -> PortfolioTarget:
    """在一次性子进程中试跑准备好的模拟快照。"""
    settings = ContextSettings(
        long_leverage=simulation_account.long_leverage, short_leverage=simulation_account.short_leverage
    )
    return _run_portfolio(
        code, settings, simulation_account=simulation_account, output=output, cache_prefix=cache_prefix
    )


def _quote_reply(request: _QuoteRequest, read_quotes: QuoteReader | None) -> dict | Exception:
    symbols = request.symbols
    if (
        not isinstance(symbols, list)
        or not 1 <= len(symbols) <= QUERY_BATCH_SIZE
        or any(
            not isinstance(symbol, str) or not 1 <= len(symbol) <= 80 or symbol.strip() != symbol for symbol in symbols
        )
    ):
        return ValueError("行情查询需要 1 至 50 个有效合约代码")
    try:
        if read_quotes is None:
            raise ValueError("未配置独立行情")
        return read_quotes(list(dict.fromkeys(symbols)))
    except (MarketDataUnavailable, ValueError, TimeoutError) as exc:
        return exc
    except Exception as exc:  # noqa: BLE001 - IPC 只回传可展示的交易接口错误
        if catalog_code(exc):
            return exc
        return MarketDataUnavailable("独立行情查询失败")


def _run_portfolio(
    code: str,
    settings: ContextSettings,
    *,
    simulation_account: SimulationAccount | None = None,
    read_quotes: QuoteReader | None = None,
    output: dict[str, str] | None = None,
    cache_prefix: str | None = None,
) -> PortfolioTarget:
    try:
        payload = run_portfolio_child(
            _run_sample_portfolio_child,
            (code, settings, simulation_account, read_quotes is not None, output is not None, cache_prefix),
            PORTFOLIO_FUNCTION_TIMEOUT_SECONDS,
            read_quotes,
            name="axile-portfolio-trial",
            output=output,
        )
    except TimeoutError:
        # @trace 组合试跑超时，已停止函数进程
        trace(PORTFOLIO_FUNCTION_TIMEOUT_SECONDS)
        raise PortfolioFunctionError("组合函数执行超时", error_type="TimeoutError") from None
    except EOFError as exc:
        raise PortfolioFunctionError("组合试跑进程异常退出", error_type="RuntimeError") from exc
    return cast(PortfolioTarget, payload)


def _child(target, pipe, args, identity):
    with enter_child(identity, probe=True):
        target(pipe, *args)


def run_portfolio_child(
    target: Callable[..., None],
    args: tuple[object, ...],
    timeout: float,
    read_quotes: QuoteReader | None = None,
    *,
    name: str | None = None,
    output: dict[str, str] | None = None,
) -> object:
    """执行子进程并按需转发取价请求，超时或失败时回收进程。"""
    context = get_context("spawn")
    parent, child = context.Pipe()
    process = context.Process(target=_child, args=(target, child, args, child_identity()), name=name, daemon=True)
    try:
        deadline = clock_monotonic() + timeout
        process.start()
        child.close()
        while (remaining := deadline - clock_monotonic()) > 0 and parent.poll(remaining):
            payload = parent.recv()
            if clock_monotonic() >= deadline:
                break
            if isinstance(payload, _QuoteRequest):
                # @trace 试跑函数请求读取行情
                trace()
                reply = _quote_reply(payload, read_quotes)
                if clock_monotonic() >= deadline:
                    break
                parent.send(reply)
                continue
            if isinstance(payload, _PartialReply):
                inherit_gap()
                payload = payload.payload
            if output is not None:
                payload, captured = cast("tuple[object, dict[str, str]]", payload)
                output.update(captured)
            if isinstance(payload, PortfolioFunctionError):
                # 函数出错处已说明原因，进程间转发只保留原始记录。
                trace(payload.error_line, payload.error_offset)
                raise payload
            return payload
        _stop_process(process)
        inherit_gap()
        raise TimeoutError
    except (EOFError, BrokenPipeError) as exc:
        if process.pid is None:
            raise
        process.join(timeout=0.1)
        inherit_gap()
        # @trace 试跑子进程异常退出
        trace(process.exitcode)
        raise EOFError from exc
    finally:
        child.close()
        parent.close()
        if process.pid is not None:
            process.join(timeout=PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS)
            _stop_process(process)
        process.close()


def run_account_portfolio(owner: StrategyAccount, code, key, options):
    """运行用户函数，复用本次执行已经校准的账户快照。"""
    from axile.shared.serialization import to_payload

    settings = ContextSettings(
        long_leverage=options["long_leverage"],
        short_leverage=options["short_leverage"],
        weight_precision=options["weight_precision"],
    )
    output = {} if options.get("capture_output") else None
    cache_prefix = options.get("trial_cache_prefix") if not key and options.get("trial") else None

    def checkpoint():
        if key:
            owner.checkpoint()
        elif clock_monotonic() >= options["deadline"]:
            raise TimeoutError("组合函数执行超时")

    try:
        if not key and not options["ready"]:
            from axile.shared.market_data import QUOTE_TIMEOUT

            target = _run_portfolio(
                code,
                settings,
                read_quotes=partial(owner.trial_quotes, timeout=QUOTE_TIMEOUT),
                output=output,
                cache_prefix=cache_prefix,
            )
        else:
            read_assets = partial(owner.portfolio_assets, key) if key else None
            if options.get("preview"):
                read_assets = owner.preview_assets
            reference_mode = options.get("reference_mode")
            context = Context(
                owner,
                read_assets=read_assets,
                settings=settings,
                reference_quote_reader=owner.reference_quote if reference_mode else None,
                use_reference_quotes=reference_mode == "default",
            )
            checkpoint()
            with capture_python_output(output):
                target = calculate_portfolio_target(
                    code,
                    context,
                    checkpoint=checkpoint,
                    cache_prefix=cache_prefix,
                    output=output,
                    trial=not key and options.get("trial", False),
                )
    except PortfolioFunctionError as exc:
        if key:
            raise
        return {"error": exc.result(), "output": output or {}}
    result = {**to_payload(target, mode="json"), "output": output or {}}
    if key and not options.get("preview") and not options.get("trial") and context._protections:
        result["protections"] = context._protections
    return result


__all__ = [
    "run_account_portfolio",
    "PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS",
    "PORTFOLIO_RPC_TIMEOUT",
    "PORTFOLIO_FUNCTION_TIMEOUT_SECONDS",
    "calculate_sample_portfolio",
    "run_portfolio_child",
]
