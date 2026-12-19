"""根据账本候选品种采集渠道规则和价格，准备策略。"""

from __future__ import annotations

from datetime import datetime, timedelta
from typing import Any

from axile.channels.schedule_clock import window_contains
from axile.common.china_futures import contract_product, get_product_sessions
from axile.common.china_stock import AUCTION_PHASES, SHANGHAI, can_cancel, stock_phase
from axile.common.market_calendar import CalendarDayDecision, evaluate_channel_calendar_moment, schedule_windows
from axile.common.order_param_model import OrderParamModel
from axile.executor.algorithms.core.base import resolve_algorithm
from axile.executor.algorithms.utils.clock import clock_now
from axile.executor.commands import answer
from axile.executor.constants.trading import OrderType
from axile.executor.execution_pump import Strategy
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


def product_deadlines(market: CalendarDayDecision, symbols, now: datetime) -> dict[str, datetime | None]:
    """只匹配本交易日内的品种窗口。缺席代表休市，None 代表连续交易。"""
    if not market.allows(now):
        return {}
    if market.channel not in ("ctp", "tq"):
        return dict.fromkeys(symbols, market.closes_at)
    ends = {}
    deadlines = {}
    for symbol in symbols:
        exchange, _, local = symbol.rpartition(".")
        product = contract_product(local, exchange)
        if not product or (market.channel == "tq" and product in {("GFEX", "pd"), ("GFEX", "pt")}):
            raise ValueError(f"{symbol} 未配置合约交易时段")
        if product not in ends:
            ends[product] = None
            for part in get_product_sessions(*product):
                if window_contains(part.time_begin, part.time_end, now.time()):
                    end = datetime.combine(now.date(), part.time_end, now.tzinfo)
                    ends[product] = end if end > now else end + timedelta(days=1)
                    break
        if ends[product] is not None:
            deadlines[symbol] = ends[product]
    return deadlines


def prepare_sessions(pump, market) -> bool:
    """在账本生成补零目标之前标明休市持仓，后续重定价共用本次结果。"""
    target = pump.target
    symbols = set(target.targets) | set(pump.book.held_symbols()) | set(target.closed_symbols)
    deadlines = product_deadlines(market, symbols.difference(target.closed_symbols), clock_now(tz=SHANGHAI))
    pump.owner._order_deadlines = deadlines
    target.closed_symbols = sorted(symbols.difference(deadlines))
    return bool(symbols) and not deadlines


def require_order_time(owner, symbol, order_type):
    """独立报单在发送前判定；计划内报单只看本轮截止时间。"""
    channel = owner.channel_type
    now = clock_now(tz=SHANGHAI)
    deadlines = owner._order_deadlines
    if deadlines is None:
        if channel not in ("ctp", "tq", "gm"):
            return
        market = evaluate_channel_calendar_moment(channel, now, windows=schedule_windows(channel))
        deadlines = product_deadlines(market, (symbol,), now)
    if symbol in deadlines and (deadlines[symbol] is None or now < deadlines[symbol]):
        if channel != "gm" or order_type == OrderType.LIMIT or stock_phase(now) not in AUCTION_PHASES:
            return
        message = "集合竞价仅允许限价委托"
    else:
        message = SESSION_CLOSED_MESSAGE
    guard = owner.get_control_session()
    raise AccountControlBlockedError(
        message,
        reason_code=COMMON_SESSION_CLOSED,
        account_id=guard.account_id if guard else None,
        execution_id=owner.account_execution_id,
        channel=channel,
        operation="place_order",
        symbol=symbol,
    )


def require_cancel_time(owner, symbol):
    """撤单有独立规则，不能将期货新单的限制套用到撤单。"""
    if owner.channel_type != "gm":
        return
    now = clock_now(tz=SHANGHAI)
    deadlines = owner._order_deadlines
    if can_cancel(stock_phase(now)):
        if deadlines and (end := deadlines.get(symbol)) is not None and now < end:
            return
        if evaluate_channel_calendar_moment("gm", now).allows(now):
            return
    raise CancelNotAllowedError("当前股票交易阶段不允许撤单，保留原委托并继续核实终态")


def plan(pump, cmd: Any) -> tuple:
    """提交合约规格，按账本的清单获取报价。"""
    quantity = pump.target.mode == "quantity"
    candidates = cmd.planning_inputs(quantity and pump.owner.order_param_model == OrderParamModel.OFFSET)
    rules = {symbol: dict(rule) for symbol, rule in pump.trade_rules.items()}
    facts = {}
    for symbol, weight, probe in candidates:
        rule = rules.setdefault(symbol, {})
        if quantity:
            rule["sizing_mode"] = "quantity"
        pump.owner._prepare_trade_symbol(symbol)
        spec = pump.owner.sizing_inputs(symbol, weight, 0.0, pump.snapshot, rule) if probe else None
        facts[symbol] = (rule.get("sizing_mode"), False, spec if isinstance(spec, Pricing) else None)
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
            error = pump.owner.market_data_error(quote, purpose="sizing") if quote else "缺少行情数据"
            errors.append((symbol, spec.reason_code, spec.sizing_mode, error, None))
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
    model = pump.owner.order_param_model
    offset = model == OrderParamModel.OFFSET
    dual = model == OrderParamModel.POSITION_SIDE
    settings = pump.config.futures_close_policy
    protect = offset and _trading.futures_product(symbol) in settings.avoid_close_today
    strategy = pump.strategies[symbol]
    name = strategy.name
    option = name == "CTP_OPTION_EXERCISE"
    limit = market = (None, None)
    policy = None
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
    return (symbol, spec, (offset, dual, protect, option), tick, limit, market, policy, None)


def _planning_market_data(
    pump, blocking: list[str], blocked: list[str], reference_symbols: tuple[str, ...]
) -> dict[str, PriceData]:
    """按账本要求阻塞取价或只读缓存。"""

    def capture(_captured_at, quotes):
        pump.reference_quotes = quotes

    market_data = pump.owner._get_planning_market_data(blocking, reference_symbols, capture)
    cached = getattr(pump.owner.broker, "_quotes", None)
    if not isinstance(cached, dict):
        return market_data
    for symbol in blocked:
        quote = cached.get(symbol)
        if quote is not None and symbol not in market_data:
            market_data[symbol] = quote
    return market_data
