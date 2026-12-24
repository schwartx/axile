"""用独立进程执行调仓信号的只读数据函数与组合。"""

from collections.abc import Callable
from dataclasses import dataclass
from functools import partial
from itertools import batched
from math import isfinite, trunc
from multiprocessing.connection import Connection
from typing import cast

from axile.channels import get_channel
from axile.channels.cn_futures import signal_contract_multiplier
from axile.channels.market_data import MarketDataConfiguration
from axile.channels.rebalance_signal import (
    SignalAccountConfig,
    SignalAccountContext,
    SignalAssets,
    SignalQuoteSource,
    signal_market_descriptor,
)
from axile.common.function_contract import accepts_context
from axile.common.python_output import capture_python_output
from axile.common.serialization import copy_data, parse_input
from axile.executor.algorithms.utils.clock import clock_now_iso
from axile.executor.models.portfolio_target import PortfolioTarget, normalize_target_weights
from axile.executor.models.unified_account_assets import Position, PositionDirection, UnifiedAccountAssets
from axile.executor.models.unified_order import TradeRecord, UnifiedOrder
from axile.executor.models.unified_price import UnifiedPriceData
from axile.server.context import Context, ContextSettings
from axile.server.contract_follow import ContractSimulation, target_symbol
from axile.server.market_data import read_configured_market_data
from axile.server.portfolio_function import PortfolioFunctionError, _error_from_exception, calculate_portfolio_target
from axile.server.portfolio_runner import (
    QUERY_BATCH_SIZE,
    ContractReader,
    QuoteReader,
    _MarketPortfolioExecutor,
    run_portfolio_child,
)
from axile.server.tushare_quotes import read_tushare_quotes


@dataclass
class SignalCalculation:
    """同一轮计算使用的账户观测与目标。"""

    assets: UnifiedAccountAssets
    target: PortfolioTarget | None
    normalized_weights: dict[str, float] | None = None
    quantities: dict[str, float] | None = None
    follow_assets: UnifiedAccountAssets | None = None
    follow_ledger: dict[str, object] | None = None
    sizing_prices: dict[str, float] | None = None
    settlement_prices: dict[str, float] | None = None

    def snapshot_fields(self) -> dict[str, object]:
        """为信号快照保留原始口径、同轮换算的数量及用价。"""
        assert self.target is not None
        return {
            "target_mode": self.target.mode,
            "raw_weights": self.target.targets,
            "normalized_weights": self.target.targets if self.target.mode == "quantity" else self.normalized_weights,
            **({"signal_quantities": self.quantities} if self.target.mode == "weight" else {}),
            **({"sizing_prices": self.sizing_prices} if self.sizing_prices is not None else {}),
        }

    def target_quantities(self) -> dict[str, float]:
        """返回信号推送使用的目标数量。"""
        return (
            self.target.targets if self.target is not None and self.target.mode == "quantity" else self.quantities or {}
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
) -> dict[str, UnifiedPriceData]:
    values = fetch(symbols)
    if not isinstance(values, dict):
        raise ValueError("行情函数必须返回按标的索引的字典")
    quotes: dict[str, UnifiedPriceData] = {}
    for symbol in symbols:
        quote = values.get(symbol)
        if quote is None:
            if allow_partial:
                continue
            raise ValueError(f"缺少行情：{symbol}")
        if not isinstance(quote, UnifiedPriceData):
            raise ValueError(f"行情函数必须返回 UnifiedPriceData：{symbol}")
        quote.validate()
        quotes[symbol] = quote
    return quotes


def _read_account_function(code: str, context: SignalAccountContext) -> SignalAssets:
    return parse_input(SignalAssets, source_function(code, "fetch_account")(context))


def _account_assets(
    assets: SignalAssets | None, account_code: str | None, context: SignalAccountContext
) -> UnifiedAccountAssets:
    if account_code:
        assets = _read_account_function(account_code, context)
    if assets is None:
        raise ValueError("缺少账户资产")
    return UnifiedAccountAssets(
        total_asset=assets.total_asset,
        available_cash=assets.available_cash,
        market_value=None,
        positions=assets.positions if assets.positions is not None else [],
        currency=assets.currency,
        update_time=clock_now_iso(),
        source="signal_function" if account_code else "signal_manual",
        extra={"positions_known": assets.positions is not None},
    )


class _SignalQueries:
    """只提供组合计算所需的数据访问，行情按组合请求读取。"""

    def __init__(
        self, assets: UnifiedAccountAssets, code: str | None, pipe: Connection, *, reuse_quotes: bool = False
    ) -> None:
        self.assets = assets
        self.code = code
        self.reuse_quotes = reuse_quotes
        self.market = _MarketPortfolioExecutor(pipe)
        self._fetch: Callable[[list[str]], object] | None = None
        self.history: Callable | None = None
        self.simulation: ContractSimulation | None = None
        self.quotes: dict[str, UnifiedPriceData] = {}

    def get_account_assets(self) -> UnifiedAccountAssets:
        return self.assets

    def get_market_data(self, symbols: list[str]) -> dict[str, UnifiedPriceData]:
        requested = symbols
        if self.reuse_quotes:
            symbols = [symbol for symbol in symbols if symbol not in self.quotes]
            if not symbols:
                return {symbol: self.quotes[symbol] for symbol in requested}
        if self.code is None:
            rows = {}
            for batch in batched(symbols, QUERY_BATCH_SIZE):
                rows.update(self.market.get_market_data(list(batch)))
        else:
            if self._fetch is None:
                self._fetch = source_function(self.code, "fetch_quotes")
                self.history = getattr(self._fetch, "__globals__", {}).get("fetch_follow_events")
            rows = _custom_quotes(self._fetch, symbols)
        self.quotes.update(rows)
        return (
            {symbol: self.quotes[symbol] for symbol in requested if symbol in self.quotes}
            if self.reuse_quotes
            else rows
        )

    def get_pending_orders(self, symbol: str | None = None) -> list[UnifiedOrder]:
        return []

    def query_trades(self, symbol: str, order_id: str) -> list[TradeRecord]:
        return []


class _SignalContext(Context):
    @property
    def positions(self) -> list[Position]:
        if self.account.extra["positions_known"] is False:
            raise ValueError("该账户尚未提供实际持仓")
        return self.account.positions


def _size_weight_target(
    market: str, targets: dict[str, float], settings: ContextSettings, queries: _SignalQueries
) -> tuple[dict[str, float], dict[str, float], dict[str, float]]:
    simulation = queries.simulation
    hedge = simulation is not None and simulation.config.follow_hedge
    if hedge:
        if any(v < 0 for v in targets.values()):
            raise ValueError("双向目标的权重必须非负，方向由 :LONG / :SHORT 指定")
        targets = {k: -v if k.endswith(":SHORT") else v for k, v in targets.items()}
    weights = normalize_target_weights(
        targets, settings.long_leverage, settings.short_leverage, settings.weight_precision
    )
    if hedge:
        weights = {k: abs(v) for k, v in weights.items()}
    active = [symbol for symbol, weight in weights.items() if weight]
    quantities = dict.fromkeys(weights, 0.0)
    prices: dict[str, float] = {}
    if not active:
        return weights, quantities, prices
    descriptor = signal_market_descriptor(market)
    assets = queries.assets
    if assets.total_asset < 0:
        raise ValueError("账户总权益为负，无法按权重换算目标数量")
    if descriptor.currency and assets.currency.strip().upper() != descriptor.currency.upper():
        raise ValueError(f"{market} 的目标换算需要以 {descriptor.currency} 计价的账户权益")
    symbols = {key: target_symbol(key, hedge) for key in active}
    missing = list(dict.fromkeys(symbol for symbol in symbols.values() if symbol not in queries.quotes))
    if simulation:
        simulation.prepare(list(dict.fromkeys(symbols.values())))
    elif missing:
        queries.get_market_data(missing)
    channel = get_channel(descriptor.channel)
    for key, symbol in symbols.items():
        quote = queries.quotes.get(symbol)
        if quote is None or not isfinite(quote.last_price) or quote.last_price <= 0:
            raise ValueError(f"{symbol} 缺少有效价格，无法换算目标数量")
        prices[key] = quote.last_price
        unit_value = quote.last_price
        if simulation:
            unit_value *= simulation.contract(symbol)["unit"]
            quantities[key] = simulation.size(symbol, assets.total_asset * weights[key] / unit_value)
        elif channel.quantize_target_quantity is not None:
            if descriptor.units.quantity_kind == "contract":
                unit_value *= signal_contract_multiplier(symbol, quote.extra)
            quantities[key] = channel.quantize_target_quantity(weights[key], assets.total_asset, unit_value)
        else:
            raw_quantity = assets.total_asset * weights[key] / unit_value
            quantities[key] = (
                trunc(raw_quantity / 100) * 100.0 if descriptor.units.quantity_kind == "share" else raw_quantity
            )
    return weights, PortfolioTarget.validate_targets(quantities), prices


def _stock_assets(
    queries: _SignalQueries,
    market: str,
    *,
    result: SignalCalculation | None = None,
    fee_bps: float = 0,
) -> None:
    from axile.server._native import _simulation

    descriptor = signal_market_descriptor(market)
    assets = queries.assets
    if descriptor.currency and assets.currency.strip().upper() != descriptor.currency.upper():
        raise ValueError(f"{market} 跟随账本需要以 {descriptor.currency} 计价")
    previous: dict[str, float] = {}
    for position in assets.positions:
        signed = -position.volume if position.direction == PositionDirection.SHORT else position.volume
        previous[position.symbol] = previous.get(position.symbol, 0) + signed
    targets = result.target_quantities() if result else previous
    symbols = [symbol for symbol in previous | targets if previous.get(symbol) or targets.get(symbol)]
    if symbols:
        queries.get_market_data(symbols)
    prices = {}
    for symbol in symbols:
        quote = queries.quotes.get(symbol)
        if quote is None or not isfinite(quote.last_price) or quote.last_price <= 0:
            raise ValueError(f"{symbol} 缺少可用于跟随记账的行情")
        prices[symbol] = quote.last_price
    del symbols
    status, equity, cash, fee, market_value, values = _simulation.settle_follow(
        assets.total_asset, assets.available_cash, fee_bps, previous, targets, prices
    )
    if status == "settled":
        positions = [
            Position(
                symbol=symbol,
                direction=PositionDirection.LONG if quantity > 0 else PositionDirection.SHORT,
                volume=abs(quantity),
                available_volume=0,
                market_value=value,
            )
            for symbol, value in zip(prices, values, strict=True)
            if (quantity := targets.get(symbol))
        ]
        assets = copy_data(
            assets,
            update={
                "total_asset": equity,
                "available_cash": cash,
                "market_value": market_value,
                "source": "signal_follow",
                "positions": positions,
                "extra": {"positions_known": True},
            },
        )
    if result is None:
        queries.assets = assets
        return
    result.settlement_prices = prices
    result.follow_assets = assets
    result.follow_ledger = {
        "status": status,
        "positions": targets if status == "settled" else previous,
        "cash": cash,
        "equity": equity,
        "fee": fee,
        "fee_bps": fee_bps,
        "currency": assets.currency,
    }


def _run_child(
    pipe: Connection,
    config: SignalAccountConfig,
    quote_code: str | None,
    metadata: SignalAccountContext,
    code: str | None,
    settings: ContextSettings | None = None,
    size_weights: bool = False,
    contract_state: dict | None = None,
    follow_prices: dict[str, float] | None = None,
    settle_follow: bool = False,
    capture_output: bool = False,
    cache_prefix: str | None = None,
) -> None:
    output: dict[str, str] | None = {} if capture_output else None
    payload: object
    try:
        assets = _account_assets(config.manual_assets, config.account_code, metadata)
        queries = _SignalQueries(assets, quote_code, pipe, reuse_quotes=config.follow_target)
        if config.follow_target:
            if signal_market_descriptor(metadata["market"]).market == "ashare":
                _stock_assets(queries, metadata["market"])
            else:
                queries.simulation = ContractSimulation(
                    queries, metadata["market"], config, contract_state, follow_prices or {}
                )
                queries.simulation.mark(settle_follow=settle_follow)
        result = SignalCalculation(queries.assets, None)
        if settle_follow and queries.simulation and queries.simulation.liquidation is not None:
            # 风险处置优先，即使组合函数异常也不能丢掉本轮强平。
            result.target = PortfolioTarget(mode="quantity", targets=queries.simulation.liquidation["positions"])
            queries.simulation.settle(result)
        elif code is not None:
            context = _SignalContext(queries, settings=settings)
            with capture_python_output(output):
                result.target = calculate_portfolio_target(code, context, cache_prefix=cache_prefix, output=output)
            if size_weights and result.target.mode == "weight":
                result.normalized_weights, result.quantities, result.sizing_prices = _size_weight_target(
                    metadata["market"], result.target.targets, context.settings, queries
                )
            if settle_follow and config.follow_target:
                if queries.simulation:
                    queries.simulation.settle(result)
                else:
                    _stock_assets(queries, metadata["market"], result=result, fee_bps=config.follow_fee_bps)
        payload = result
    except BaseException as error:  # noqa: BLE001 - 子进程负责回传用户函数错误
        payload = error if isinstance(error, PortfolioFunctionError) else _error_from_exception(error)
    try:
        pipe.send((payload, output) if capture_output else payload)
    finally:
        pipe.close()


def _read_channel_quotes(
    source: SignalQuoteSource,
    symbols: list[str],
    timeout: float,
    *,
    market_config: MarketDataConfiguration | None = None,
    starts: dict[str, int] | None = None,
) -> dict[str, UnifiedPriceData]:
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

            from axile.executor.trading_calendar import trading_day
            from axile.server.cron import SCHEDULER_TIMEZONE

            for quote in rows.values():
                local = datetime.fromtimestamp(quote.timestamp / 1000, SCHEDULER_TIMEZONE)
                quote.extra["trading_day"] = trading_day(local).strftime("%Y%m%d")
        if source.kind == "ctp":
            from axile.server.execution.worker_backend.manager import get_worker_backend_manager

            catalog = get_worker_backend_manager().instrument_catalog
            for quote in rows.values():
                if (
                    (exchange := quote.extra.get("exchange_id"))
                    and (instrument := catalog.cached_signal_specs(f"{exchange}.{quote.symbol}"))
                    and instrument.has_specs
                ):
                    quote.extra.update(volume_multiple=instrument.multiplier, price_tick=instrument.tick)
        return rows
    return read_tushare_quotes(source.url, source.token, symbols, timeout)


def _read_quote_test(code: str, symbols: list[str]) -> dict[str, UnifiedPriceData]:
    return _custom_quotes(source_function(code, "fetch_quotes"), symbols, allow_partial=True)


def _run_test_child(pipe: Connection, read: Callable[[], object]) -> None:
    try:
        pipe.send(read())
    except BaseException as error:  # noqa: BLE001 - 子进程负责回传用户函数错误
        pipe.send(error if isinstance(error, PortfolioFunctionError) else _error_from_exception(error))
    finally:
        pipe.close()


def run_signal_quote_test(code: str, symbols: list[str], timeout: float) -> dict[str, UnifiedPriceData]:
    """单独执行行情草稿，沿用信号计算的进程隔离和超时回收。"""
    read = partial(_read_quote_test, code, symbols)
    return cast(dict[str, UnifiedPriceData], _run_isolated_signal(_run_test_child, (read,), timeout))


def run_signal_account_test(code: str, context: SignalAccountContext, timeout: float) -> SignalAssets:
    """单独执行开户草稿里的账户函数，并保留未知持仓与空仓的区别。"""
    read = partial(_read_account_function, code, context)
    return cast(SignalAssets, _run_isolated_signal(_run_test_child, (read,), timeout))


def run_signal(
    config: SignalAccountConfig,
    metadata: SignalAccountContext,
    code: str | None,
    timeout: float,
    settings: ContextSettings | None = None,
    *,
    size_weights: bool = False,
    contract_state: dict | None = None,
    follow_prices: dict[str, float] | None = None,
    settle_follow: bool = False,
    output: dict[str, str] | None = None,
    cache_prefix: str | None = None,
    read_contracts: ContractReader | None = None,
    market_config: MarketDataConfiguration | None = None,
) -> SignalCalculation:
    """用与组合试跑相同的进程隔离策略，超时后终止计算。"""
    source = config.quote_source
    quote_code = source.code if source.kind == "custom" else None
    starts = (
        {leg["symbol"]: leg["time"] for leg in contract_state["legs"].values()}
        if contract_state and source.kind == "channel"
        else {}
    )
    read_quotes = (
        partial(_read_channel_quotes, source, market_config=market_config, starts=starts)
        if source.kind != "custom" and (code is not None or config.follow_target)
        else None
    )
    args = (
        config,
        quote_code,
        metadata,
        code,
        settings,
        size_weights,
        contract_state,
        follow_prices,
        settle_follow,
        output is not None,
        cache_prefix,
    )
    return cast(
        SignalCalculation,
        _run_isolated_signal(_run_child, args, timeout, read_quotes, read_contracts=read_contracts, output=output),
    )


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
