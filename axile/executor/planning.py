"""根据账本候选品种采集渠道规则和价格，准备策略。"""

from __future__ import annotations

from typing import Any

from axile.common.order_param_model import OrderParamModel
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.commands import answer
from axile.executor.constants.trading import OrderType
from axile.executor.execution_pump import Strategy
from axile.executor.models.execution_result import TargetSizingDecision
from axile.executor.order_volume_limits import user_max_single_order_size
from axile.executor.pricing import ConvertedPricing, Pricing
from axile.executor.request import resolve_params
from axile.server._native import _trading
from axile.server._native._trading import PriceData

type ObjectDict = dict[str, object]
type TradeRule = ObjectDict


def plan(pump, cmd: Any) -> tuple:
    """提交渠道时段与合约规格，按账本的清单获取报价。"""
    quantity = pump.target.mode == "quantity"
    candidates = cmd.planning_inputs(quantity and pump.owner.order_param_model == OrderParamModel.OFFSET)
    rules: dict[str, TradeRule] = {}
    sessions = {}
    facts = {}
    for symbol, weight, probe in candidates:
        if symbol not in rules:
            rules[symbol] = dict(pump.policy.trade_rules.get(symbol, ()))
        rule = rules[symbol]
        if quantity:
            rule["sizing_mode"] = "quantity"
        session = sessions[symbol] = pump.owner._symbol_session_block(symbol)
        spec = pump.owner.sizing_inputs(symbol, weight, 0.0, pump.snapshot, rule) if probe else None
        facts[symbol] = (rule.get("sizing_mode"), session is not None, spec if isinstance(spec, Pricing) else None)
    blocking, cached, references, unchanged = cmd.quote_requests(pump.owner.ledger, facts)
    quotes = _planning_market_data(pump, blocking, cached, tuple(references))
    commands = []
    errors = []
    for symbol, weight, _ in candidates:
        rule = rules[symbol]
        quote = quotes.get(symbol)
        if symbol in unchanged:
            reference = pump.reference_quotes.get(symbol)
            price = reference.reference_price if reference else 0.0
            spec = pump.owner.sizing_inputs(symbol, weight, price, pump.snapshot, rule)
        else:
            spec = pump.owner.pricing(symbol, weight, pump.snapshot, quote, rule)
        session = sessions[symbol]
        active = session is None and isinstance(spec, Pricing)
        config = pump.policy.for_symbol(symbol)
        if active:
            config = resolve_params(config)
        name = str(config.get("method") or pump.policy.algorithm.get("method", "SINGLE-MAKER"))
        strategy = pump.strategies.get(symbol)
        if strategy is None:
            strategy = pump.strategies[symbol] = Strategy(name)
        if active or (strategy.function is None and quote is not None):
            strategy.initial = quote
        strategy.pricing = spec if isinstance(spec, ConvertedPricing) else None
        if isinstance(spec, TargetSizingDecision):
            strategy.rejection = spec
            error = None
            if session is None:
                error = pump.owner.market_data_error(quote, purpose="sizing") if quote else "缺少行情数据"
            errors.append((symbol, spec.reason_code, spec.sizing_mode, error, session))
        else:
            strategy.rejection = None
            commands.append(_strategy(pump, strategy, symbol, rule, config.get("params"), spec, session))
    return answer(plans=commands, errors=errors)


def _strategy(
    pump,
    strategy: Strategy,
    symbol: str,
    rule: TradeRule,
    params: Any,
    spec: Pricing,
    session: tuple[str, str] | None,
) -> tuple:
    model = pump.owner.order_param_model
    offset = model == OrderParamModel.OFFSET
    dual = model == OrderParamModel.POSITION_SIDE
    settings = pump.policy.futures_close_policy
    protect = offset and _trading.futures_product(symbol) in settings.avoid_close_today
    name = strategy.name
    option = name == "CTP_OPTION_EXERCISE"
    tick = None
    limit = market = (None, None)
    policy = None
    if session is None:
        if (session_context := pump.gm_session) is not None:
            rule["gm_session"] = session_context
        tick = strategy.tick = pump.owner.get_tick_size(symbol)
        strategy.function = resolve_algorithm(name, pump.owner.channel_type, model)
        strategy.params = params
        strategy.rules = rule
        if offset:
            policy = (pump.owner.futures_exchange(symbol), settings.overrides, settings.fallback)
            limit = pump.owner.get_order_volume_bounds(symbol, OrderType.LIMIT, rule)
            market = pump.owner.get_order_volume_bounds(symbol, OrderType.MARKET, rule)
        elif spec.kind == "gm":
            limit = market = (None, user_max_single_order_size(rule))
    return (symbol, spec, (offset, dual, protect, option), tick, limit, market, policy, session)


def _planning_market_data(
    pump, blocking: list[str], blocked: list[str], reference_symbols: tuple[str, ...]
) -> dict[str, PriceData]:
    """按账本要求阻塞取价或只读缓存。"""

    def capture(_captured_at, quotes):
        pump.reference_quotes = quotes

    market_data = pump.owner._get_planning_market_data(blocking, reference_symbols, capture)
    cached = getattr(pump.owner, "_quotes", None)
    if not isinstance(cached, dict):
        return market_data
    for symbol in blocked:
        quote = cached.get(symbol)
        if quote is not None and symbol not in market_data:
            market_data[symbol] = quote
    return market_data
