"""根据账本候选品种采集渠道规则和价格，准备策略。"""

from __future__ import annotations

from collections.abc import Callable
from datetime import datetime
from typing import Any

from axile.channels import get_channel
from axile.common.china_stock import AUCTION_PHASES, SHANGHAI, can_cancel, stock_phase
from axile.common.market_calendar import CalendarDayDecision, evaluate_channel_calendar_moment, schedule_windows
from axile.common.order_param_model import OrderParamModel
from axile.executor import catalog_execution, market_data_validation, pricing, quota
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.commands import answer
from axile.executor.constants.trading import OrderType
from axile.executor.execution_pump import Strategy
from axile.executor.futures_close_policy import FuturesClosePolicy
from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.order_cancellation import CancelNotAllowedError
from axile.executor.order_volume_limits import user_max_single_order_size
from axile.executor.pricing import ConvertedPricing, Pricing
from axile.executor.quota import AccountControlBlockedError
from axile.executor.request import resolve_params
from axile.executor.session_closed import COMMON_SESSION_CLOSED, SESSION_CLOSED_MESSAGE
from axile.server._native import _trading
from axile.server._native._trading import PriceData

type ObjectDict = dict[str, object]
type TradeRule = ObjectDict


def market_window(market: CalendarDayDecision, now: datetime):
    """把入口的日历结论和上海本地时刻一次性交给引擎。"""
    midnight = now.replace(hour=0, minute=0, second=0, microsecond=0)
    return (
        market.channel,
        market.allows(now),
        int(midnight.timestamp()),
        now.hour * 60 + now.minute,
        int(market.closes_at.timestamp()) if market.closes_at else None,
    )


def prepare_sessions(pump, market) -> bool:
    """本轮引擎输入只构造一次，报单和重定价共用同一交易范围。"""
    prepared = _trading.prepare_execution(pump, market_window(market, clock_now(tz=SHANGHAI)))
    pump.prepared = prepared
    return prepared.all_closed


def require_order_time(owner, symbol, order_type):
    """独立报单在发送前判定；计划内报单只看本轮截止时间。"""
    channel = owner.channel_type
    now = clock_now(tz=SHANGHAI)
    prepared = owner.executor.prepared if owner.executor else None
    if prepared is None:
        if channel not in ("ctp", "tq", "gm"):
            return
        market = evaluate_channel_calendar_moment(channel, now, windows=schedule_windows(channel))
        allowed = symbol in _trading.product_deadlines(market_window(market, now), [symbol])
    else:
        allowed = prepared.allows(symbol, now.timestamp())
    if allowed:
        if channel != "gm" or order_type == OrderType.LIMIT or stock_phase(now) not in AUCTION_PHASES:
            return
        message = "集合竞价仅允许限价委托"
    else:
        message = SESSION_CLOSED_MESSAGE
    guard = quota.get_control_session(owner)
    raise AccountControlBlockedError(
        message,
        reason_code=COMMON_SESSION_CLOSED,
        account_id=guard.account_id if guard else None,
        execution_id=(owner.executor.execution_id if owner.executor else None),
        channel=channel,
        operation="place_order",
        symbol=symbol,
    )


def require_cancel_time(owner, symbol):
    """撤单有独立规则，不能将期货新单的限制套用到撤单。"""
    if owner.channel_type != "gm":
        return
    now = clock_now(tz=SHANGHAI)
    prepared = owner.executor.prepared if owner.executor else None
    if can_cancel(stock_phase(now)):
        if prepared is not None and prepared.allows(symbol, now.timestamp()):
            return
        if evaluate_channel_calendar_moment("gm", now).allows(now):
            return
    raise CancelNotAllowedError("当前股票交易阶段不允许撤单，保留原委托并继续核实终态")


def plan(pump, cmd: Any) -> tuple:
    """提交合约规格，按账本的清单获取报价。"""
    quantity = pump.target.mode == "quantity"
    candidates = cmd.planning_inputs(quantity and order_param_model(pump.runtime) == OrderParamModel.OFFSET)
    rules = {symbol: dict(rule) for symbol, rule in pump.trade_rules.items()}
    facts = {}
    for symbol, weight, probe in candidates:
        rule = rules.setdefault(symbol, {})
        if quantity:
            rule["sizing_mode"] = "quantity"
        catalog_execution._prepare_trade_symbol(pump.runtime, symbol)
        spec = pricing.sizing_inputs(pump.runtime, symbol, weight, 0.0, pump.snapshot, rule) if probe else None
        facts[symbol] = (rule.get("sizing_mode"), spec if isinstance(spec, Pricing) else None)
    blocking, references, unchanged = cmd.quote_requests(pump.runtime.ledger, facts)
    quotes = _planning_market_data(pump, blocking, tuple(references))
    commands = []
    errors = []
    for symbol, weight, _ in candidates:
        rule = rules[symbol]
        quote = quotes.get(symbol)
        if symbol in unchanged:
            reference = pump.reference_quotes.get(symbol)
            price = reference.reference_price if reference else 0.0
            spec = pricing.sizing_inputs(pump.runtime, symbol, weight, price, pump.snapshot, rule)
        else:
            spec = pricing.pricing(pump.runtime, symbol, weight, pump.snapshot, quote, rule)
        active = isinstance(spec, Pricing)
        config = pump.algorithm_for(symbol)
        if active:
            config = resolve_params(config)
        name = str(config.get("method") or pump.algorithm.get("method", "SINGLE-MAKER"))
        strategy = pump.strategies.get(symbol)
        if strategy is None:
            strategy = pump.strategies[symbol] = Strategy(name)
        if active or (strategy.function is None and quote is not None):
            strategy.initial = quote
        strategy.pricing = spec if isinstance(spec, ConvertedPricing) else None
        strategy.rejection = spec if isinstance(spec, TargetSizingDecision) else None
        if isinstance(spec, TargetSizingDecision):
            error = (
                market_data_validation.quote_error(pump.runtime, quote, purpose="sizing") if quote else "缺少行情数据"
            )
            errors.append((symbol, spec.reason_code, spec.sizing_mode, error))
        else:
            commands.append(_strategy(pump, symbol, rule, config.get("params"), spec))
    return answer(plans=commands, errors=errors)


def _strategy(
    pump,
    symbol: str,
    rule: TradeRule,
    params: Any,
    spec: Pricing,
) -> tuple:
    model = order_param_model(pump.runtime)
    offset = model == OrderParamModel.OFFSET
    settings = pump.config.futures_close_policy
    strategy = pump.strategies[symbol]
    name = strategy.name
    limit = market = (None, None)
    policy = None
    if (session_context := pump.gm_session) is not None:
        rule["gm_session"] = session_context
    tick = strategy.tick = tick_size(pump.runtime, symbol)
    strategy.function = resolve_algorithm(name, pump.runtime.channel_type, model)
    strategy.params = params
    strategy.rules = rule
    if offset:
        policy = (
            futures_exchange(pump.runtime, symbol),
            settings.overrides,
            settings.fallback,
            settings.avoid_close_today,
        )
        limit = get_order_volume_bounds(pump.runtime, symbol, OrderType.LIMIT)
        market = get_order_volume_bounds(pump.runtime, symbol, OrderType.MARKET)
    cap = user_max_single_order_size(rule) if offset or spec.kind == "gm" else None
    return (symbol, spec, model.value, name, tick, limit, market, cap, policy)


def _planning_market_data(pump, blocking: list[str], reference_symbols: tuple[str, ...]) -> dict[str, PriceData]:
    """按引擎提供的清单取价。"""

    def capture(_captured_at, quotes):
        pump.reference_quotes = quotes

    return _get_planning_market_data(pump.runtime, blocking, reference_symbols, capture)


def single_close_offset(runtime, symbol, sell, volume):
    """按账户持仓和当前交易所规则选择平仓标志。"""
    policy = runtime.executor.config.futures_close_policy if runtime.executor else FuturesClosePolicy()
    return runtime.ledger.single_close_offset(
        symbol, sell, volume, (futures_exchange(runtime, symbol), policy.overrides, policy.fallback)
    )


def futures_exchange(runtime, symbol):
    """期货合约所属交易所。"""
    catalog_execution._prepare_trade_symbol(runtime, symbol)
    return runtime.broker.futures_exchange(symbol)


def get_order_volume_bounds(runtime, symbol, order_type=OrderType.LIMIT, trade_rule=None):
    """合并交易所限制与本轮用户上限。"""
    from axile.executor.order_volume_limits import effective_max_order_volume, user_max_single_order_size

    if trade_rule is not None and not isinstance(trade_rule, dict):
        raise ValueError("trade_rule 必须是字典")
    if runtime.channel_type == "tq":
        return 1, user_max_single_order_size(trade_rule)
    if runtime.channel_type == "ctp":
        return effective_max_order_volume(runtime.broker._instruments.get(symbol), order_type, trade_rule)
    raise NotImplementedError("此渠道没有期货合约")


def _get_planning_market_data(
    runtime,
    symbols: list[str],
    reference_symbols: tuple[str, ...],
    capture_references: Callable[[float, dict[str, PriceData]], None],
) -> dict[str, PriceData]:
    """同步读取必需报价和同一时刻已有的参考价。"""
    if runtime.channel_type in ("ctp", "tq"):
        catalog_execution.prepare_quotes(runtime, symbols)
        quotes, references = runtime.broker._get_planning_market_data(symbols, reference_symbols)
        if references is not None:
            capture_references(*references)
        return quotes
    return dict(runtime.get_market_data(symbols)) if symbols else {}


def order_param_model(runtime) -> OrderParamModel:
    """返回当前渠道的订单参数模型."""
    if runtime.channel_type in ("sim", "rebalance_signal"):
        return runtime.broker.order_param_model
    try:
        return get_channel(runtime.channel_type).order_param_model
    except KeyError:
        return OrderParamModel.UNKNOWN


def tick_size(runtime, symbol):
    """按需加载合约后读取报价步长。"""
    catalog_execution.prepare_quotes(runtime, [symbol])
    return runtime.broker.get_tick_size(symbol)
