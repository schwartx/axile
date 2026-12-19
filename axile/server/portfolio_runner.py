"""账户组合计算、独立组合试跑与信号数据函数。"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from multiprocessing import get_context
from multiprocessing.connection import Connection
from typing import TYPE_CHECKING, cast

from axile.channels.market_data import MarketDataUnavailable
from axile.channels.simulation import SimulationAccount
from axile.common.python_output import capture_python_output
from axile.common.serialization import copy_data
from axile.executor.algorithms.utils.clock import clock_monotonic
from axile.executor.models.portfolio_target import PortfolioTarget
from axile.server._native._trading import AccountAssets, Order, PriceData, Trade
from axile.server.context import Context, ContextSettings, PortfolioExecutor
from axile.server.portfolio_function import (
    PortfolioFunctionError,
    _error_from_exception,
    calculate_portfolio_target,
)

if TYPE_CHECKING:
    from axile.executor.core import Executor
    from axile.server.account_runtime.runtime import AccountRuntime

PORTFOLIO_FUNCTION_TIMEOUT_SECONDS = 30.0
"""单次组合函数允许占用的最大墙钟时间."""

PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS = 5.0
"""子进程返回结果和退出的通信余量."""


type QuoteReader = Callable[[list[str], float], dict[str, PriceData]]
type ContractReader = Callable[[list[str], float], dict[str, dict]]
QUERY_BATCH_SIZE = 50


@dataclass(frozen=True, slots=True)
class _QuoteRequest:
    symbols: list[str]
    contracts: bool = False


class _MarketPortfolioExecutor:
    """通过父进程读取共享行情；账户读取需要就绪的交易会话。"""

    def __init__(self, pipe: Connection) -> None:
        self._pipe = pipe

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        return self._request(_QuoteRequest(symbols))

    def contract_parameters(self, symbols: list[str]) -> dict[str, dict]:
        """只请求参与跟随的合约参数，来源账户由父进程固定。"""
        return self._request(_QuoteRequest(symbols, contracts=True))

    def _request(self, request: _QuoteRequest) -> dict:
        self._pipe.send(request)
        result = self._pipe.recv()
        if isinstance(result, Exception):
            raise result
        return result

    def get_account_assets(self) -> AccountAssets:
        raise ValueError("读取资产或持仓需要先连接交易账户")

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        raise ValueError("读取委托需要先连接交易账户")

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        raise ValueError("读取成交需要先连接交易账户")


class SimulationPortfolioExecutor:
    """仅实现 PortfolioExecutor 查询协议，不提供真实渠道或交易方法。"""

    def __init__(self, snapshot: SimulationAccount) -> None:
        self._snapshot = copy_data(snapshot, deep=True)
        self._quotes = {quote.symbol: quote for quote in self._snapshot.quotes}

    def get_account_assets(self) -> AccountAssets:
        return self._snapshot.account

    def get_market_data(self, symbols: list[str]) -> dict[str, PriceData]:
        missing = [symbol for symbol in symbols if symbol not in self._quotes]
        if missing:
            raise ValueError(f"缺少模拟行情: {', '.join(missing)}")
        return {symbol: self._quotes[symbol] for symbol in symbols}

    def get_pending_orders(self, symbol: str | None = None) -> list[Order]:
        return []

    def query_trades(self, symbol: str, order_id: str) -> list[Trade]:
        return []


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
        executor: PortfolioExecutor | None = None
        if simulation_account is not None:
            executor = SimulationPortfolioExecutor(simulation_account)
        elif read_market:
            executor = _MarketPortfolioExecutor(connection)
        with capture_python_output(output):
            result = calculate_portfolio_target(code, Context(executor, settings=settings))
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


def _quote_reply(
    request: _QuoteRequest, read_quotes: QuoteReader | None, remaining: float, read_contracts: ContractReader | None
) -> dict | Exception:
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
        if request.contracts:
            if read_contracts is None:
                raise ValueError("未配置合约参数来源")
            return read_contracts(list(dict.fromkeys(symbols)), remaining)
        if read_quotes is None:
            raise ValueError("未配置独立行情")
        return read_quotes(list(dict.fromkeys(symbols)), min(remaining, 5.0))
    except (MarketDataUnavailable, ValueError, TimeoutError) as exc:
        return exc
    except Exception:  # noqa: BLE001 - IPC 只回传可展示的渠道错误
        return MarketDataUnavailable("合约参数读取失败" if request.contracts else "独立行情查询失败")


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
    read_contracts: ContractReader | None = None,
    output: dict[str, str] | None = None,
) -> object:
    """执行子进程并按需转发取价请求，超时或失败时回收进程。"""
    context = get_context("spawn")
    parent, child = context.Pipe()
    process = context.Process(target=target, args=(child, *args), name=name, daemon=True)
    try:
        process.start()
        child.close()
        deadline = clock_monotonic() + timeout
        while (remaining := deadline - clock_monotonic()) > 0 and parent.poll(remaining):
            payload = parent.recv()
            if isinstance(payload, _QuoteRequest):
                remaining = deadline - clock_monotonic()
                if remaining <= 0:
                    break
                parent.send(_quote_reply(payload, read_quotes, remaining, read_contracts))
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
):
    """复用同一轮的起始资产，离线试跑只提供独立行情。"""
    from axile.server.account_runtime.runtime import bounded
    from axile.server.execution.inputs import resolve_account_leverages
    from axile.server.native_store import native_call

    long, short = resolve_account_leverages(account)
    overrides = leverage_overrides or {}
    settings = ContextSettings(
        long_leverage=overrides.get("long_leverage", long),
        short_leverage=overrides.get("short_leverage", short),
        weight_precision=account.weight_precision,
    )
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
        )

    def calculate(executor):
        ctp = cast("Executor", executor) if str(account.trade_channel) == "ctp" else None
        reference = None
        closed_symbol = None
        if ctp is not None:
            from functools import partial

            from axile.executor.ctp.settlement import closed_portfolio_symbol, get_valuation_quote

            if not execution_id:
                reference = partial(get_valuation_quote, ctp)
            if execution_id or preview:
                closed_symbol = partial(closed_portfolio_symbol, ctp)
        context_type = Context
        if preview:
            from axile.server.rebalance_preview import PreviewContext

            context_type = PreviewContext
        context = context_type(
            cast(PortfolioExecutor, executor),
            settings=settings,
            reference_quote_reader=reference,
            use_reference_quotes=reference is not None and not trial and not preview,
            session_closed_symbol=closed_symbol,
        )
        if execution_id:
            _ = context.account
        with capture_python_output(output):
            target = calculate_portfolio_target(code, context)
        target.closed_symbols = sorted(context.closed_symbols)
        target.reference_quotes = context.reference_quotes
        return target

    if not execution_id:
        return await bounded(runtime.read_sync, account, calculate, seconds=PORTFOLIO_FUNCTION_TIMEOUT_SECONDS)

    def run():
        return calculate(runtime.bind_execution(account, execution_id, trigger_source="portfolio_calculation"))

    return await bounded(run, seconds=PORTFOLIO_FUNCTION_TIMEOUT_SECONDS)


__all__ = [
    "calculate_portfolio",
    "PORTFOLIO_FUNCTION_IPC_GRACE_SECONDS",
    "PORTFOLIO_FUNCTION_TIMEOUT_SECONDS",
    "calculate_market_portfolio",
    "calculate_sample_portfolio",
    "run_portfolio_child",
]
