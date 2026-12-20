"""指数成交强度下，比较本方、改善一跳和对手价的预计成本。"""

from dataclasses import dataclass
from math import ceil, exp, expm1, floor, isfinite
from typing import Annotated

from msgspec import Meta

from axile.executor.algorithms.common.limits import execute_slice
from axile.executor.algorithms.common.params import BaseAlgorithmParams
from axile.executor.algorithms.core.base import ALL_ORDER_PARAM_MODELS, register_algorithm
from axile.executor.algorithms.core.context import AlgorithmContext, Quote


@dataclass(kw_only=True)
class FillProbabilityParams(BaseAlgorithmParams):
    """距对手价的指数成交强度及落空成本。"""

    passive_seconds: Annotated[int, Meta(ge=1, le=3600, title="首次报价最长等待（秒）")] = 30
    max_cost_ticks: Annotated[float, Meta(gt=0, le=100, title="相对到达中价最大让价（跳）")] = 2.0
    touch_rate: Annotated[float, Meta(gt=0, le=100, title="距对手一跳时的成交强度（每秒）")] = 0.00135
    thin_factor: Annotated[float, Meta(gt=0, le=100, title="本方挂量较少时的强度倍数")] = 6.185
    decay: Annotated[float, Meta(ge=0, le=20, title="每多一跳的强度衰减系数")] = 3.743
    miss_cost_ticks: Annotated[float, Meta(gt=0, le=100, title="等待落空的预计额外成本（跳）")] = 0.25


def choose_price(quote: Quote, buy: bool, tick: float, seconds: float, params: FillProbabilityParams) -> float:
    """以立即吃单为基准，对候选限价比较预计节省的跳数。"""
    own, opposite = (quote.bids[0], quote.asks[0]) if buy else (quote.asks[0], quote.bids[0])
    sign = 1 if buy else -1
    spread = round(sign * (opposite[0] - own[0]) / tick)
    best_price, best_saving = opposite[0], 0.0
    for distance in sorted({spread, spread - 1}):
        if distance <= 0:
            continue
        rate = params.touch_rate * exp(-params.decay * (distance - 1))
        if own[1] <= opposite[1]:
            rate *= params.thin_factor
        probability = -expm1(-rate * seconds)
        saving = probability * distance - (1 - probability) * params.miss_cost_ticks
        if saving > best_saving:
            best_price, best_saving = opposite[0] - sign * distance * tick, saving
    return best_price


def protected_price(price: float, mid: float, tick: float, cap: float, buy: bool) -> float:
    """将到达价保护向保守一侧对齐到可报价格。"""
    if buy:
        return min(price, floor(round(mid / tick + cap, 9)) * tick)
    return max(price, ceil(round(mid / tick - cap, 9)) * tick)


@register_algorithm(
    "FILL-PROBABILITY",
    params_class=FillProbabilityParams,
    order_param_models=ALL_ORDER_PARAM_MODELS,
    label="成交概率限价",
    description="按距离与可等待时间估计成交概率，比较等候收益和未成交代价。",
)
async def fill_probability(ctx: AlgorithmContext) -> None:
    """以成交概率选择首笔限价，截止前按价格保护补量。"""
    params: FillProbabilityParams = ctx.params

    deadline = ctx.start + params.max_wait_seconds
    quote = ctx.quote
    tick = ctx.tick_size
    if not quote.book_valid or tick is None or not isfinite(tick) or tick <= 0:
        raise ValueError("限价执行需要有效双边盘口和最小价位")
    mid = (quote.bid + quote.ask) / 2
    details = ctx.memory.setdefault("slice_details", [])
    for first in (True, False):
        wait = deadline - ctx.now
        if wait <= 0:
            return
        state = ctx.progress()
        if state.finished:
            return
        if not first:
            quote = ctx.quote
            if not quote.book_valid:
                raise ValueError("限价执行需要有效双边盘口")
        opposite, depth = quote.asks[0] if ctx.buy else quote.bids[0]
        price = opposite
        if first:
            wait = min(wait, params.passive_seconds)
            price = choose_price(quote, ctx.buy, tick, wait, params)
        price = protected_price(price, mid, tick, params.max_cost_ticks, ctx.buy)
        if price <= 0:
            raise ValueError("保护范围内无有效报价")
        quantity = state.available
        if first and (price >= opposite if ctx.buy else price <= opposite):
            quantity = min(quantity, depth)
        detail = await execute_slice(ctx, quantity, price, min(deadline, ctx.now + wait))
        details.append(detail)
        if detail.get("skipped"):
            return
