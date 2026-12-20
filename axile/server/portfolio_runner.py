"""账户组合计算、独立组合试跑与信号数据函数。"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from multiprocessing import get_context
from multiprocessing.connection import Connection
from typing import TYPE_CHECKING, cast

from axile.channels.market_data import MarketDataUnavailable
from axile.channels.simulation import SimulationAccount
from axile.common.python_output import capture_python_output
from axile.common.serialization import copy_data
from axile.executor import asset_observations
from axile.executor.algorithms.utils.clock import clock_monotonic, operation_budget
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server._native._trading import PriceData
from axile.server.context import Context, ContextSettings
from axile.server.portfolio_function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)

if TYPE_CHECKING:
    from axile.server.account_runtime.runtime import AccountRuntime

PORTFOLIO_FUNCTION_TIMEOUT_SECONDS = 30.0
"""手动试算、刷新或预览共用的时间上限。"""

PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS = 5.0
"""子进程返回结果和退出的通信余量."""

PORTFOLIO_RPC_TIMEOUT = PORTFOLIO_FUNCTION_TIMEOUT_SECONDS + PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS


type QuoteReader = Callable[[list[str], float], dict[str, PriceData]]
QUERY_BATCH_SIZE = 50


@dataclass(frozen=True, slots=True)
class _QuoteRequest:
    symbols: list[str]


def _run_sample_portfolio_child(
    connection: Connection,
    code: str,
    settings: ContextSettings,
    simulation_account: SimulationAccount | None,
    read_market: bool,
    capture_output: bool,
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
            result = calculate_portfolio_target(code, context)
        payload = {"mode": result.mode, "targets": result.targets}
    except BaseException as exc:  # noqa: BLE001 - 子进程边界统一回传结构化错误
        payload = exc if isinstance(exc, PortfolioFunctionError) else _error_from_exception(exc)
    try:
        connection.send((payload, output) if capture_output else payload)
    finally:
        connection.close()


def _stop_process(process: object) -> None:
    """终止并收割仍在运行的样例子进程."""
    is_alive = getattr(process, "is_alive")
    join = getattr(process, "join")
    terminate = getattr(process, "terminate")
    if is_alive():
        terminate()
        join(timeout=2.0)
    if is_alive():
        kill = getattr(process, "kill", None)
        if callable(kill):
            kill()
        join(timeout=2.0)


def calculate_sample_portfolio(
    code: str,
    *,
    timeout: float = PORTFOLIO_FUNCTION_TIMEOUT_SECONDS,
    leverage_overrides: dict[str, float] | None = None,
    simulation_account: SimulationAccount | None = None,
    output: dict[str, str] | None = None,
) -> PortfolioTarget:
    """在一次性子进程中试跑；保留无账户内部调用兼容，不用于正式目标保存。"""
    values = (
        {"long_leverage": simulation_account.long_leverage, "short_leverage": simulation_account.short_leverage}
        if simulation_account is not None
        else {}
    )
    values.update(leverage_overrides or {})
    return _run_portfolio(
        code, ContextSettings(**values), timeout=timeout, simulation_account=simulation_account, output=output
    )


def calculate_market_portfolio(
    code: str,
    settings: ContextSettings,
    read_quotes: QuoteReader,
    *,
    timeout: float = PORTFOLIO_FUNCTION_TIMEOUT_SECONDS,
    output: dict[str, str] | None = None,
) -> PortfolioTarget:
    """在独立子进程按需取行情，复用主服务的行情源和配置。"""
    return _run_portfolio(code, settings, timeout=timeout, read_quotes=read_quotes, output=output)


def _quote_reply(request: _QuoteRequest, read_quotes: QuoteReader | None, remaining: float) -> dict | Exception:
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
        return read_quotes(list(dict.fromkeys(symbols)), min(remaining, 5.0))
    except (MarketDataUnavailable, ValueError, TimeoutError) as exc:
        return exc
    except Exception:  # noqa: BLE001 - IPC 只回传可展示的渠道错误
        return MarketDataUnavailable("独立行情查询失败")


def _run_portfolio(
    code: str,
    settings: ContextSettings,
    *,
    timeout: float,
    simulation_account: SimulationAccount | None = None,
    read_quotes: QuoteReader | None = None,
    output: dict[str, str] | None = None,
) -> PortfolioTarget:
    try:
        payload = run_portfolio_child(
            _run_sample_portfolio_child,
            (code, settings, copy_data(simulation_account, deep=True), read_quotes is not None, output is not None),
            timeout,
            read_quotes,
            name="axile-portfolio-trial",
            output=output,
        )
    except TimeoutError:
        raise _error_from_exception(TimeoutError(f"自定义组合函数执行超时（{timeout:g}s）")) from None
    except EOFError as exc:
        raise _error_from_exception(RuntimeError(f"组合试跑子进程异常退出: {exc}")) from exc
    return PortfolioTarget.from_result(payload)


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
    process = context.Process(target=target, args=(child, *args), name=name, daemon=True)
    try:
        deadline = clock_monotonic() + timeout
        process.start()
        child.close()
        while (remaining := deadline - clock_monotonic()) > 0 and parent.poll(remaining):
            payload = parent.recv()
            remaining = deadline - clock_monotonic()
            if remaining <= 0:
                break
            if isinstance(payload, _QuoteRequest):
                parent.send(_quote_reply(payload, read_quotes, remaining))
                continue
            if output is not None:
                payload, captured = cast("tuple[object, dict[str, str]]", payload)
                output.update(captured)
            if isinstance(payload, PortfolioFunctionError):
                raise payload
            return payload
        _stop_process(process)
        raise TimeoutError
    except (EOFError, BrokenPipeError) as exc:
        if process.pid is None:
            raise
        process.join(timeout=0.1)
        raise EOFError(f"exitcode={process.exitcode}") from exc
    finally:
        child.close()
        parent.close()
        if process.pid is not None:
            process.join(timeout=PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS)
            _stop_process(process)
        process.close()


async def calculate_portfolio(
    runtime: AccountRuntime,
    account,
    code,
    *,
    execution_id=None,
    leverage_overrides=None,
    trial=False,
    output=None,
    preview=False,
    deadline: float | None = None,
):
    """复用同一轮的起始资产，离线试跑只提供独立行情。"""
    from axile.server.execution.inputs import resolve_account_leverages
    from axile.server.native_store import native_call

    long, short = resolve_account_leverages(account)
    overrides = leverage_overrides or {}
    settings = ContextSettings(
        long_leverage=overrides.get("long_leverage", long),
        short_leverage=overrides.get("short_leverage", short),
        weight_precision=account.weight_precision,
    )
    controller = runtime.executor.controller if execution_id else None
    if controller is not None:
        deadline = controller.deadline
    elif deadline is None:
        deadline = clock_monotonic() + PORTFOLIO_FUNCTION_TIMEOUT_SECONDS
    assert deadline is not None
    if not execution_id and not runtime.ready:
        from axile.channels import get_channel
        from axile.server.connection_state import AccountConnectionUnavailable
        from axile.server.market_data import read_market_data

        if not trial or get_channel(str(account.trade_channel)).configure_market_data is None:
            raise AccountConnectionUnavailable("账户当前未就绪，无法读取组合资产")

        return await native_call(
            calculate_market_portfolio,
            code,
            settings,
            lambda symbols, timeout: read_market_data(
                str(account.trade_channel), account.account_config, symbols, timeout=timeout
            ),
            output=output,
            timeout=deadline - clock_monotonic(),
        )

    def calculate(owner: AccountRuntime, read_assets=None):
        reference = None
        if str(account.trade_channel) == "ctp" and not execution_id:
            from axile.executor.ctp.settlement import get_valuation_quote

            reference = partial(get_valuation_quote, owner)
        if preview:
            read_assets = partial(owner.ledger.read_assets, None, execution=None)
        context = Context(
            owner,
            read_assets=read_assets,
            settings=settings,
            reference_quote_reader=reference,
            use_reference_quotes=reference is not None and not trial and not preview,
        )
        if execution_id:
            _ = context.account
        with capture_python_output(output):
            target = calculate_portfolio_target(code, context, checkpoint=checkpoint)
        target.reference_quotes = context.reference_quotes
        return target

    def checkpoint():
        if controller is not None:
            if controller.cancel_event.is_set() or clock_monotonic() >= deadline:
                controller.checkpoint(runtime.ledger)
        elif clock_monotonic() >= deadline:
            raise TimeoutError("组合计算超时")

    if not execution_id:
        with operation_budget(deadline):
            return await native_call(runtime.read_sync, account, calculate)

    def run():
        from axile.server.account_runtime.execution import bind_execution

        pump = bind_execution(runtime, account, execution_id, trigger_source="portfolio_calculation")
        pump.controller.checkpoint(runtime.ledger)
        return calculate(
            runtime,
            partial(asset_observations.initial_assets, runtime, execution_id, deadline=pump.controller.deadline),
        )

    with operation_budget(deadline):
        return await native_call(run)


__all__ = [
    "calculate_portfolio",
    "PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS",
    "PORTFOLIO_RPC_TIMEOUT",
    "PORTFOLIO_FUNCTION_TIMEOUT_SECONDS",
    "calculate_market_portfolio",
    "calculate_sample_portfolio",
    "run_portfolio_child",
]
